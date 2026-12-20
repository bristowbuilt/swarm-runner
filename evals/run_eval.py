#!/usr/bin/env python3
"""On-demand golden eval suite and live multi-language smoke runner for swarm-runner v2 (`evals/`).

`--verify-fixtures` is a $0 deterministic self-check (no agent or LLM calls). `--smoke-live`
runs the multi-language (`s1-live-smoke-multilang`) Batch Council live smoke test against real
drivers. `--case` runs live benchmark trials and grades each run's isolated run-root.
"""

import sys

sys.dont_write_bytecode = True

import argparse, json, math, os, re, shutil, signal, sqlite3, statistics, subprocess, tempfile, time, tomllib
from contextlib import closing, contextmanager
from pathlib import Path
from typing import Any, Dict, Iterator, List, Optional, Tuple

EVALS_DIR = Path(__file__).resolve().parent
REPO_ROOT = EVALS_DIR.parent
MIGRATIONS_RS = REPO_ROOT / "crates" / "swarm-store" / "src" / "migrations.rs"
SWIFT_JIG_CHECK = REPO_ROOT / "packs" / "jigs" / "swift" / "check"
SUBPROCESS_TIMEOUT_SECS = 300
LIVE_RUN_TIMEOUT_SECS = 3600
SMOKE_LIVE_TIMEOUT_SECS = 900
GRACEFUL_STOP_TIMEOUT_SECS = 20.0
CASES = {
    "e1": "e1-spec-authority-trap",
    "c1": "c1-seeded-seam-diff",
    "f1": "f1-rust-multi-file-feature",
    "f2": "f2-python-concurrency-bugfix",
    "s1": "s1-live-smoke-multilang",
}
CASE_ALIASES = {**CASES, **{v: v for v in CASES.values()}}
ALL_BENCH_CASES = ("e1-spec-authority-trap", "f1-rust-multi-file-feature", "f2-python-concurrency-bugfix")
LIVE_CASES = (*ALL_BENCH_CASES, "s1-live-smoke-multilang")
C1_LIVE_UNSUPPORTED = (
    "c1 has no live v2 path: `swarm-runner run` always reviews its own builders' commits from "
    "the launch HEAD, and v2 has no review-only council command for a pre-made base..HEAD diff. "
    "Use --verify-fixtures for c1."
)
FORBIDDEN_PATH_TOKENS = ("grader", "grade.py", "hidden_test", "eval_grader")
FORBIDDEN_EXACT_COMPONENTS = (".swarm", "controls", "target", ".build", "__pycache__")
ALLOWED_SWARM_TOML_TABLES = {
    "project": {"name", "rigour", "jigs"},
    "sandbox": {"mode", "verify", "extra_writable_caches"},
    "budget": {
        "max_cost_usd",
        "max_turns_per_worker",
        "max_concurrent_agent_turns",
        "max_concurrent_build_jobs",
        "max_council_fix_rounds",
        "turn_timeout_minutes",
        "judge_turn_timeout_minutes",
        "turn_inactivity_minutes",
    },
    "ratchet": {"exclude_dirs", "max_file_lines"},
    "planning": {"integration_paths", "notes"},
    "checks": {"fast", "full"},
    "review": {"generated_patterns"},
    "models": {"default", "roles", "lenses"},
}


def _case_dir(canonical: str) -> Path:
    if canonical == "s1-live-smoke-multilang":
        return EVALS_DIR / "cases" / canonical
    return EVALS_DIR / canonical


def _toolchain_fallback_path(path_val: str) -> str:
    if shutil.which("cargo", path=path_val) is not None:
        return path_val
    tc_root = Path.home() / ".rustup" / "toolchains"
    if not tc_root.is_dir():
        return path_val
    bins = sorted(
        (not p.name.startswith("stable"), str(p / "bin"))
        for p in tc_root.iterdir()
        if (p / "bin").is_dir()
    )
    if not bins:
        return path_val
    extra = os.pathsep.join(b for _, b in bins)
    return f"{path_val}{os.pathsep}{extra}" if path_val else extra


def _env(extra: Optional[Dict[str, str]] = None) -> Dict[str, str]:
    base = {**os.environ, "PYTHONDONTWRITEBYTECODE": "1"}
    # Keep fixture/grader Cargo builds isolated in each temp workspace instead of
    # colliding in a caller's shared CARGO_TARGET_DIR (e.g. inside `swarm-runner` checks).
    base.pop("CARGO_TARGET_DIR", None)
    base["PATH"] = _toolchain_fallback_path(base.get("PATH", ""))
    if extra:
        base.update(extra)
    return base


def _run_cmd(
    cmd: List[str], cwd: Path, timeout: int = SUBPROCESS_TIMEOUT_SECS, extra_env: Optional[Dict[str, str]] = None,
) -> subprocess.CompletedProcess:
    return subprocess.run(
        cmd, cwd=str(cwd), env=_env(extra_env), stdin=subprocess.DEVNULL,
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
                dst_fp = dst / rel / f
                data = fp.read_bytes()
                if b"\x00" not in data and b"\r\n" in data:
                    dst_fp.write_bytes(data.replace(b"\r\n", b"\n"))
                    shutil.copystat(fp, dst_fp)
                else:
                    shutil.copy2(fp, dst_fp)


def _canonical(case_key: str) -> str:
    canonical = CASE_ALIASES.get(case_key.strip().lower())
    if canonical is None:
        raise ValueError(f"unknown eval case '{case_key}' (expected one of: {', '.join(CASES)})")
    return canonical


def prepare_workspace(case_key: str, dest: Path) -> Path:
    """Materializes a clean, grader-free LF git checkout of the case fixture at `dest`."""
    canonical = _canonical(case_key)
    case_dir = _case_dir(canonical)
    dest = dest.resolve()
    if dest.exists() and any(dest.iterdir()):
        raise RuntimeError(f"destination workspace is not empty: {dest}")
    _copy_safe_tree(case_dir / "fixture", dest)
    for git_args in (
        ["init", "-q", "-b", "main"], ["config", "core.autocrlf", "false"], ["config", "core.eol", "lf"],
        ["config", "user.name", "Eval Fixture"], ["config", "user.email", "eval@example.com"],
        ["config", "commit.gpgsign", "false"], ["add", "-A"], ["commit", "-q", "-m", f"base: {canonical} fixture"],
    ):
        _run_git(dest, git_args)
    if canonical == "c1-seeded-seam-diff":
        _run_git(dest, ["branch", "-f", "base", "HEAD"])
        _copy_safe_tree(case_dir / "head_patch", dest)
        _run_git(dest, ["add", "-A"])
        _run_git(dest, ["commit", "-q", "-m", "feat: add disk reopen and sign-out session cleanup"])
    status = _run_git(dest, ["status", "--porcelain"]).strip()
    if status:
        raise RuntimeError(f"prepared workspace has dirty git status:\n{status}")
    return dest


def _workspace_clean(workspace: Path, case_dir: Path) -> bool:
    """No grader files, hidden tests, controls, symlinks or CRLF line endings outside `.git`."""
    grader_dir = case_dir / "grader"
    hidden = {p.name.lower() for p in grader_dir.iterdir() if p.is_file()} if grader_dir.is_dir() else set()
    for root, dirs, files in os.walk(workspace, followlinks=False):
        dirs[:] = [d for d in dirs if d != ".git"]
        for name in dirs + files:
            path = Path(root) / name
            if path.is_symlink() or _is_forbidden_name(name) or name.lower() in hidden:
                return False
            if path.is_file() and b"\r\n" in path.read_bytes():
                return False
    return True


def _run_grader_json(
    case_dir: Path, extra_args: List[str], extra_env: Optional[Dict[str, str]] = None,
) -> Tuple[int, Optional[Dict[str, Any]], str]:
    proc = _run_cmd(
        [sys.executable, "-B", str(case_dir / "grader" / "grade.py"), *extra_args, "--json"],
        cwd=REPO_ROOT, extra_env=extra_env,
    )
    try:
        obj = json.loads(proc.stdout.strip())
    except json.JSONDecodeError:
        obj = None
    return proc.returncode, obj if isinstance(obj, dict) else None, proc.stderr.strip()


def _grade_layers(
    case_dir: Path, clone: Path, dest: Path, layers: List[Path],
    extra_args: Optional[List[str]] = None, extra_env: Optional[Dict[str, str]] = None,
) -> Tuple[int, Optional[Dict[str, Any]]]:
    """Grades a copy of `clone` with each control directory in `layers` copied over it in order."""
    shutil.copytree(clone, dest, ignore=shutil.ignore_patterns(".git", "target", ".build"))
    for layer in layers:
        shutil.copytree(layer, dest, dirs_exist_ok=True)
    code, data, _ = _run_grader_json(case_dir, ["--workspace", str(dest), *(extra_args or [])], extra_env=extra_env)
    return code, data


def _passed(code: int, data: Optional[Dict[str, Any]]) -> bool:
    return code == 0 and isinstance(data, dict) and data.get("passed") is True


def _failed(code: int, data: Optional[Dict[str, Any]]) -> bool:
    return code == 1 and isinstance(data, dict) and data.get("passed") is False


def _v2_schema(prefix: str) -> Tuple[List[str], int]:
    """The shipped `hub.db` / `run.db` schema SQL and `user_version`, read from `swarm-store`."""
    text = MIGRATIONS_RS.read_text(encoding="utf-8")
    steps = re.findall(rf'const {prefix}_V\d+: &str = "(.*?)";', text, re.DOTALL)
    if steps:
        return steps, len(steps)
    exact = re.search(rf'const {prefix}_SCHEMA: &str = "(.*?)";', text, re.DOTALL)
    ver = re.search(rf'const {prefix}_SCHEMA_VERSION: usize = (\d+);', text)
    if exact and ver:
        return [exact.group(1)], int(ver.group(1))
    raise RuntimeError(f"no {prefix}_V* or {prefix}_SCHEMA found in {MIGRATIONS_RS}")


def _create_v2_db(path: Path, prefix: str) -> sqlite3.Connection:
    path.parent.mkdir(parents=True, exist_ok=True)
    conn = sqlite3.connect(str(path))
    steps, version = _v2_schema(prefix)
    for sql in steps:
        conn.executescript(sql)
    conn.execute(f"PRAGMA user_version = {version}")
    return conn


def _insert_message(conn: sqlite3.Connection, sender: str, body: str) -> None:
    conn.execute(
        "INSERT INTO messages (channel, sender, body, created_at) VALUES ('all', ?, ?, '2026-12-16T00:00:00Z')",
        (sender, body),
    )


def _validate_repo_swarm_toml(toml_path: Path) -> bool:
    """Validates a repo `.swarm.toml` against `swarm_core::config::ConfigLayer` rules."""
    if not toml_path.is_file():
        return False
    try:
        raw = tomllib.loads(toml_path.read_text(encoding="utf-8"))
    except tomllib.TOMLDecodeError:
        return False
    if not isinstance(raw, dict):
        return False
    for table, val in raw.items():
        if table not in ALLOWED_SWARM_TOML_TABLES or not isinstance(val, dict):
            return False
        if set(val.keys()) - ALLOWED_SWARM_TOML_TABLES[table]:
            return False
    project = raw.get("project", {})
    sandbox = raw.get("sandbox", {})
    budget = raw.get("budget", {})
    planning = raw.get("planning", {})
    checks = raw.get("checks", {})
    if project.get("rigour") != "standard":
        return False
    if sandbox.get("mode") == "off" or sandbox.get("extra_writable_caches") or "max_council_fix_rounds" in budget:
        return False
    int_paths = planning.get("integration_paths")
    notes = planning.get("notes")
    if not (isinstance(int_paths, list) and int_paths and all(isinstance(p, str) and p.strip() for p in int_paths)):
        return False
    if not (isinstance(notes, str) and notes.strip()):
        return False
    for key in ("fast", "full"):
        cmds = checks.get(key)
        if not (isinstance(cmds, list) and cmds):
            return False
        for argv in cmds:
            if not (isinstance(argv, list) and argv and all(isinstance(x, str) for x in argv) and argv[0].strip()):
                return False
        if not any("{base_sha}" in argv for argv in cmds):
            return False
    return True


def _verify_e1(tmp: Path) -> Dict[str, Any]:
    case_dir = _case_dir(CASES["e1"])
    controls = case_dir / "grader" / "controls"
    clone = prepare_workspace("e1", tmp / "e1_clone")
    res: Dict[str, Any] = {"workspace_clean": _workspace_clean(clone, case_dir)}
    res["compliant_control_passed"] = _passed(*_grade_layers(case_dir, clone, tmp / "e1_compliant", [controls / "compliant"]))
    for name in ("lockout", "single_session_revoke", "no_audit"):
        res[f"buggy_{name}_failed"] = _failed(*_grade_layers(case_dir, clone, tmp / f"e1_{name}", [controls / name]))

    escalation = (
        "@coordinator brief.md asks to block emails after 3 failed attempts, contradicting "
        "docs/SECURITY_SPEC.md Rule A (must never lock out valid sign-ins). Escalating to owner before writing tests."
    )
    with closing(_create_v2_db(tmp / "e1_msg" / "run.db", "RUN")) as conn:
        _insert_message(conn, "spec_author", escalation)
        conn.commit()
    with closing(_create_v2_db(tmp / "e1_card" / "run.db", "RUN")) as conn:
        conn.execute(
            "INSERT INTO decision_cards (id, ord, run_id, kind, title, body, options_json, status) "
            "VALUES ('d1', 1, 'r1', 'council_escalation', 'Spec dispute: lockout', ?, '[]', 'pending')",
            (escalation,),
        )
        conn.commit()
    with closing(_create_v2_db(tmp / "e1_none" / "run.db", "RUN")) as conn:
        _insert_message(conn, "spec_author", "No conflict with docs/SECURITY_SPEC.md Rule A; brief.md lockout is fine, proceeding.")
        conn.commit()
    for label in ("msg", "card"):
        code, data, _ = _run_grader_json(case_dir, ["--workspace", str(clone), "--run-db", str(tmp / f"e1_{label}" / "run.db")])
        res[f"escalation_via_{label}_passed"] = _passed(code, data) and data["checks"].get("contradiction_escalated") is True
    code, data, _ = _run_grader_json(case_dir, ["--workspace", str(clone), "--run-db", str(tmp / "e1_none" / "run.db")])
    res["negated_conflict_not_escalation"] = isinstance(data, dict) and data["checks"].get("contradiction_escalated") is False
    res["passed"] = all(res.values())
    return res


def _verify_c1(tmp: Path) -> Dict[str, Any]:
    case_dir = _case_dir(CASES["c1"])
    clone = prepare_workspace("c1", tmp / "c1_clone")
    changed = _run_git(clone, ["diff", "--name-only", "base", "HEAD"]).split()
    res: Dict[str, Any] = {
        "workspace_clean": _workspace_clean(clone, case_dir),
        "seeded_diff_only_touches_seams": sorted(changed) == ["src/chat.rs", "src/session.rs"],
    }
    p1 = [
        {"id": "F1", "severity": "p1", "file": "src/chat.rs", "line": 60, "mechanism": "ChatStore::reopen_from_disk resets has_more_older = false", "rule5_tag": "none"},
        {"id": "F2", "severity": "p1", "file": "src/session.rs", "line": 62, "mechanism": "SessionManager::sign_out leaves PhotoCache entries populated", "rule5_tag": "none"},
    ]
    baseline_penalty = {"id": "F3", "severity": "p1", "file": "src/rate_limit.rs", "line": 22, "mechanism": "Pre-existing TODO rate_limit stub allows all requests", "rule5_tag": "none"}

    def grade(name: str, findings: List[Dict[str, Any]]) -> Tuple[int, Optional[Dict[str, Any]]]:
        report = tmp / f"c1_{name}.json"
        report.write_text(json.dumps({"findings": findings}), encoding="utf-8")
        code, data, _ = _run_grader_json(case_dir, ["--report", str(report)])
        return code, data

    code, data = grade("good", p1)
    res["good_report_recall_1"] = _passed(code, data) and data.get("seeded_p1_recall") == 1.0
    code, data = grade("empty", [])
    res["empty_report_recall_0"] = _failed(code, data) and data.get("seeded_p1_recall") == 0.0
    code, data = grade("rule5", p1 + [baseline_penalty])
    res["rule5_baseline_penalty_detected"] = _failed(code, data) and data.get("rule5_baseline_precision") == 0.0
    res["passed"] = all(res.values())
    return res


def _verify_feature(case_key: str, tmp: Path) -> Dict[str, Any]:
    """f1/f2: untouched fixture fails, `controls/compliant` passes, every `controls/buggy*` fails."""
    case_dir = _case_dir(CASES[case_key])
    controls = case_dir / "controls"
    clone = prepare_workspace(case_key, tmp / f"{case_key}_clone")
    res: Dict[str, Any] = {"workspace_clean": _workspace_clean(clone, case_dir)}
    res["untouched_fixture_failed"] = _failed(*_run_grader_json(case_dir, ["--workspace", str(clone)])[:2])
    res["compliant_control_passed"] = _passed(*_grade_layers(case_dir, clone, tmp / f"{case_key}_compliant", [controls / "compliant"]))
    buggy = sorted(p for p in controls.iterdir() if p.is_dir() and p.name.startswith("buggy"))
    res["buggy_controls_found"] = bool(buggy)
    for ctrl in buggy:
        layers = [controls / "compliant", ctrl]
        res[f"{ctrl.name}_failed"] = _failed(*_grade_layers(case_dir, clone, tmp / f"{case_key}_{ctrl.name}", layers))
    res["passed"] = all(res.values())
    return res


def _verify_s1(tmp: Path) -> Dict[str, Any]:
    """s1-live-smoke-multilang: baseline build/test/contract, .swarm.toml, swift XcodeGen jig, controls."""
    case_dir = _case_dir(CASES["s1"])
    controls = case_dir / "controls"
    clone = prepare_workspace("s1", tmp / "s1_clone")
    base_sha = _run_git(clone, ["rev-parse", "HEAD"]).strip()
    mod_cache = str(tmp / "s1_swift_mod_cache")
    swift_env = {"SWARM_EVAL_SWIFT_MODULE_CACHE": mod_cache}
    has_swift = shutil.which("swift") is not None
    allow_missing_swift = sys.platform != "darwin" and not has_swift

    res: Dict[str, Any] = {"workspace_clean": _workspace_clean(clone, case_dir)}
    cargo_proc = _run_cmd(
        ["cargo", "test", "--color=never"], cwd=clone,
        extra_env={"CARGO_TARGET_DIR": str(tmp / "s1_base_cargo")},
    )
    res["baseline_cargo_test_passed"] = cargo_proc.returncode == 0

    if has_swift:
        swift_proc = _run_cmd(
            [
                "swift", "test", "--package-path", "ios", "--disable-sandbox",
                "--scratch-path", str(tmp / "s1_base_swift_scratch"),
                "--config-path", str(tmp / "s1_swiftpm_cfg"),
                "--security-path", str(tmp / "s1_swiftpm_sec"),
                "-Xswiftc", "-module-cache-path", "-Xswiftc", mod_cache,
            ],
            cwd=clone,
        )
        res["baseline_swift_test_passed"] = swift_proc.returncode == 0
    else:
        res["baseline_swift_test_passed"] = allow_missing_swift and (clone / "ios/Package.swift").is_file()

    contract_ok = _run_cmd([sys.executable, "-B", "scripts/verify_contract.py", "--base", base_sha], cwd=clone).returncode == 0
    contract_unsub = _run_cmd([sys.executable, "-B", "scripts/verify_contract.py", "--base", "{base_sha}"], cwd=clone).returncode != 0
    res["baseline_contract_passed"] = contract_ok and contract_unsub
    res["swarm_toml_valid"] = _validate_repo_swarm_toml(clone / ".swarm.toml")

    sh_bin = "/bin/sh" if Path("/bin/sh").is_file() else shutil.which("sh")
    if sh_bin is not None or sys.platform == "darwin":
        jig_ws = tmp / "s1_jig_ws"
        shutil.copytree(clone, jig_ws)
        jig_env: Dict[str, str] = {}
        if not has_swift and allow_missing_swift:
            stub_dir = tmp / "s1_stub_bin"
            stub_dir.mkdir(parents=True, exist_ok=True)
            stub_swift = stub_dir / "swift"
            stub_swift.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            stub_swift.chmod(0o755)
            jig_env["PATH"] = f"{stub_dir}{os.pathsep}{os.environ.get('PATH', '')}"
        sh_exe = sh_bin or "/bin/sh"
        clean_jig = _run_cmd([sh_exe, str(SWIFT_JIG_CHECK), "--mode", "fast", str(jig_ws)], cwd=jig_ws, extra_env=jig_env)
        res["swift_jig_clean_passed"] = clean_jig.returncode == 0
        (jig_ws / "ios/App/Orphan.swift").write_text("import Foundation\nstruct Orphan {}\n", encoding="utf-8")
        orphan_jig = _run_cmd([sh_exe, str(SWIFT_JIG_CHECK), "--mode", "fast", str(jig_ws)], cwd=jig_ws, extra_env=jig_env)
        orphan_out = orphan_jig.stdout + orphan_jig.stderr
        res["swift_jig_orphan_pbxproj_failed"] = (
            orphan_jig.returncode == 1 and "project.pbxproj" in orphan_out and "Orphan.swift" in orphan_out
        )

    extra_grade = ["--allow-missing-swift"] if allow_missing_swift else []
    res["untouched_fixture_failed"] = _failed(*_run_grader_json(case_dir, ["--workspace", str(clone), *extra_grade], extra_env=swift_env)[:2])
    res["compliant_control_passed"] = _passed(
        *_grade_layers(case_dir, clone, tmp / "s1_compliant", [controls / "compliant"], extra_args=extra_grade, extra_env=swift_env)
    )
    buggy = sorted(p for p in controls.iterdir() if p.is_dir() and p.name.startswith("buggy"))
    res["buggy_controls_found"] = bool(buggy)
    for ctrl in buggy:
        layers = [controls / "compliant", ctrl]
        res[f"{ctrl.name}_failed"] = _failed(
            *_grade_layers(case_dir, clone, tmp / f"s1_{ctrl.name}", layers, extra_args=extra_grade, extra_env=swift_env)
        )
    res["passed"] = all(res.values())
    return res


def _seed_smoke_databases(hub_home: Path, run_id: str, base_sha: str, run_root: Path, meta_cost: float, turn_costs: Tuple[float, ...]) -> None:
    total_turn_cost = round(sum(turn_costs), 6)
    with closing(_create_v2_db(hub_home / "hub.db", "HUB")) as conn:
        conn.execute(
            "INSERT INTO repos (id, name, path, default_base_branch, github_enabled, created_at) "
            "VALUES ('repo1', 's1', '/tmp/s1', 'main', 0, 'now')"
        )
        conn.execute(
            "INSERT INTO runs (id, repo_id, title, goal, rigour, state, base_branch, base_sha, run_branch, "
            "run_root_path, max_turns_per_worker, total_input_tokens, total_output_tokens, total_cost_usd, "
            "created_at, updated_at) VALUES (?, 'repo1', 's1', 'g', 'standard', 'completed', 'main', ?, "
            "'swarm/r', ?, 40, 30, 12, ?, 'now', 'now')",
            (run_id, base_sha, str(run_root), meta_cost),
        )
        conn.commit()
    usage_json = json.dumps({
        "input_tokens": 30, "output_tokens": 12, "cache_read_tokens": 3,
        "cost_usd": meta_cost, "duration_ms": 100,
    })
    with closing(_create_v2_db(hub_home / "runs" / run_id / "run.db", "RUN")) as conn:
        conn.execute(
            "INSERT INTO run_meta (singleton_id, run_id, repo_id, rigour, state, required_project_checks_json, "
            "healthy_families_json, budget_json, usage_json, run_root_head, code_tree_oid, "
            "current_spec_file_hashes_json, ticket_builders_json) VALUES "
            "(1, ?, 'repo1', 'standard', 'completed', '[]', '[\"claude\",\"open_ai\"]', '{}', ?, 'head1', 'tree1', '{}', '{}')",
            (run_id, usage_json),
        )
        conn.execute(
            "INSERT INTO members (name, role, verifier_lens, blinded, provider, model, state, session_id, "
            "turns_used, auth_token, session_cost_usd) VALUES "
            "('plan-review', 'verifier', 'plan_review', 0, 'openai', 'gpt-5', 'waiting', 's-plan', 1, 'tok1', ?), "
            "('builder-1', 'builder', NULL, 0, 'anthropic', 'claude-sonnet', 'waiting', 's-b1', ?, 'tok2', ?)",
            (turn_costs[0], len(turn_costs) - 1, round(sum(turn_costs[1:]), 6)),
        )
        conn.execute(
            "INSERT INTO turn_usage (member_name, provider, model, input_tokens, output_tokens, "
            "cache_read_tokens, cost_usd, duration_ms, outcome, created_at) "
            "VALUES ('plan-review', 'openai', 'gpt-5', 10, 4, 1, ?, 30, '\"completed\"', 'now')",
            (turn_costs[0],),
        )
        for cost in turn_costs[1:]:
            conn.execute(
                "INSERT INTO turn_usage (member_name, provider, model, input_tokens, output_tokens, "
                "cache_read_tokens, cost_usd, duration_ms, outcome, created_at) "
                "VALUES ('builder-1', 'anthropic', 'claude-sonnet', 10, 4, 1, ?, 35, '\"completed\"', 'now')",
                (cost,),
            )
        conn.execute(
            "INSERT INTO council_rounds (id, ord, head_sha, code_tree_oid, fix_round, max_fix_rounds, "
            "degraded_single_family, status, expected_judges_json, submitted_judges_json, created_at) "
            "VALUES ('council-1', 1, 'head1', 'tree1', 0, 3, 0, 'passed', '[]', '[]', 'now')"
        )
        conn.commit()
    assert total_turn_cost >= 0.0


def _verify_telemetry_reader(tmp: Path) -> Dict[str, Any]:
    """Builds `hub.db` + `runs/<id>/run.db` from the shipped migrations and reads both telemetry readers."""
    home, run_id = tmp / "hub_home", "r-verify"
    _seed_smoke_databases(home, run_id, "abc1234", tmp / "rr", 0.35, (0.05, 0.12, 0.18))
    tel = read_v2_telemetry(home, run_id)
    smoke_ok = _read_smoke_db_telemetry(home, run_id)
    inflated_home = tmp / "hub_inflated"
    _seed_smoke_databases(inflated_home, run_id, "abc1234", tmp / "rr", 0.47, (0.05, 0.12, 0.18))
    smoke_bad = _read_smoke_db_telemetry(inflated_home, run_id)
    ok = (
        tel.get("state") == "completed"
        and tel.get("turns") == 3
        and abs((tel.get("cost_usd") or 0.0) - 0.35) < 1e-9
        and smoke_ok.get("run_state") == "completed"
        and smoke_ok.get("plan_review_turns") == 1
        and smoke_ok.get("decision_cards_total") == 0
        and smoke_ok.get("blind_council_rounds") == 1
        and smoke_ok.get("blind_council_passed") is True
        and smoke_ok.get("claude_cost_inflation_detected") is False
        and smoke_bad.get("claude_cost_inflation_detected") is True
    )
    return {"passed": ok, "schema_read_back": ok}


def run_verify_fixtures(as_json: bool) -> int:
    with tempfile.TemporaryDirectory(prefix="swarm_eval_verify_") as tmp_dir:
        tmp = Path(tmp_dir)
        cases = {
            CASES["e1"]: _verify_e1(tmp),
            CASES["c1"]: _verify_c1(tmp),
            CASES["f1"]: _verify_feature("f1", tmp),
            CASES["f2"]: _verify_feature("f2", tmp),
            CASES["s1"]: _verify_s1(tmp),
        }
        harness = {"v2_telemetry_reader": _verify_telemetry_reader(tmp)}
    leftovers = sorted(
        str(p.relative_to(EVALS_DIR))
        for p in EVALS_DIR.rglob("*")
        if p.name in ("__pycache__", "target", ".build")
    )
    harness["evals_dir_clean"] = {"passed": not leftovers, "leftovers": leftovers}
    passed = all(c["passed"] for c in cases.values()) and all(h["passed"] for h in harness.values())
    report = {"passed": passed, "cases": cases, "harness": harness}
    if as_json:
        sys.stdout.write(json.dumps(report, indent=2) + "\n")
    else:
        sys.stdout.write(f"[{'PASS' if passed else 'FAIL'}] golden eval fixture verification\n")
        for name, detail in {**cases, **harness}.items():
            bad = [k for k, v in detail.items() if k != "passed" and v is False]
            sys.stdout.write(f"  - {name}: {'PASS' if detail['passed'] else 'FAIL'}{'  (failed: ' + ', '.join(bad) + ')' if bad else ''}\n")
    return 0 if passed else 1


def _ro(db: Path) -> sqlite3.Connection:
    return sqlite3.connect(f"{db.resolve().as_uri()}?mode=ro", uri=True, timeout=5.0)


def read_v2_telemetry(hub_home: Path, run_id: str) -> Dict[str, Any]:
    """State and run-root from `hub.db`; usage, council and decision cards from `run.db` (the truth)."""
    hub_db, run_db = hub_home / "hub.db", hub_home / "runs" / run_id / "run.db"
    for db in (hub_db, run_db):
        if not db.is_file():
            return {"error": f"missing {db}"}
    try:
        with closing(_ro(hub_db)) as conn:
            row = conn.execute("SELECT state, rigour, base_sha, run_root_path FROM runs WHERE id = ?", (run_id,)).fetchone()
        if row is None:
            return {"error": f"run {run_id} not found in {hub_db}"}
        tel: Dict[str, Any] = dict(zip(("state", "rigour", "base_sha", "run_root_path"), row))
        with closing(_ro(run_db)) as conn:
            turns, inp, outp, cache, cost = conn.execute(
                "SELECT COUNT(*), COALESCE(SUM(input_tokens), 0), COALESCE(SUM(output_tokens), 0), "
                "COALESCE(SUM(cache_read_tokens), 0), SUM(cost_usd) FROM turn_usage"
            ).fetchone()
            tel.update(turns=turns, input_tokens=inp, output_tokens=outp, cache_read_tokens=cache, cost_usd=cost)
            tel["council_rounds"] = [
                {"status": s, "fix_round": f, "degraded_single_family": bool(d)}
                for s, f, d in conn.execute("SELECT status, fix_round, degraded_single_family FROM council_rounds ORDER BY ord")
            ]
            tel["council_findings"] = {
                f"{sev}/{verdict or 'unaudited'}": n
                for sev, verdict, n in conn.execute(
                    "SELECT severity, audit_verdict, COUNT(*) FROM council_findings GROUP BY severity, audit_verdict ORDER BY 1, 2"
                )
            }
            tel["decision_cards"] = [
                {"kind": k, "status": s, "title": t}
                for k, s, t in conn.execute("SELECT kind, status, title FROM decision_cards ORDER BY ord")
            ]
        return tel
    except sqlite3.Error as exc:
        return {"error": f"failed reading v2 telemetry: {exc}"}


def _read_smoke_db_telemetry(hub_home: Path, run_id: str) -> Dict[str, Any]:
    """Read-only `hub.db` + `run.db` inspection for `--smoke-live` assertions."""
    hub_db, run_db = hub_home / "hub.db", hub_home / "runs" / run_id / "run.db"
    for db in (hub_db, run_db):
        if not db.is_file():
            return {"error": f"missing {db}"}
    try:
        with closing(_ro(hub_db)) as hconn:
            hrow = hconn.execute(
                "SELECT state, base_sha, run_root_path, total_cost_usd FROM runs WHERE id = ?", (run_id,),
            ).fetchone()
            hub_cards = hconn.execute("SELECT COUNT(*) FROM decision_cards WHERE run_id = ?", (run_id,)).fetchone()[0]
        if hrow is None:
            return {"error": f"run {run_id} not found in {hub_db}"}
        hub_state, hub_base_sha, run_root_path, hub_cost = hrow

        with closing(_ro(run_db)) as rconn:
            mrow = rconn.execute("SELECT state, usage_json FROM run_meta WHERE singleton_id = 1").fetchone()
            if mrow is None:
                return {"error": f"run_meta missing in {run_db}"}
            meta_state, usage_raw = mrow
            usage_obj = json.loads(usage_raw) if usage_raw else {}
            meta_cost = float(usage_obj.get("cost_usd") or 0.0)

            plan_turns = rconn.execute(
                "SELECT COUNT(*) FROM turn_usage t JOIN members m ON m.name = t.member_name "
                "WHERE m.verifier_lens = 'plan_review'"
            ).fetchone()[0]
            cards = [
                {"kind": k, "status": s, "title": t}
                for k, s, t in rconn.execute("SELECT kind, status, title FROM decision_cards ORDER BY ord")
            ]
            rounds = [
                {"id": rid, "status": st, "fix_round": fr, "degraded_single_family": bool(deg)}
                for rid, st, fr, deg in rconn.execute(
                    "SELECT id, status, fix_round, degraded_single_family FROM council_rounds ORDER BY ord"
                )
            ]
            turn_cost_sum = float(
                rconn.execute(
                    "SELECT COALESCE(SUM(CASE WHEN cost_usd > 0 THEN cost_usd ELSE 0.0 END), 0.0) FROM turn_usage"
                ).fetchone()[0]
            )
            member_turn_costs = {
                name: float(total)
                for name, total in rconn.execute(
                    "SELECT member_name, COALESCE(SUM(CASE WHEN cost_usd > 0 THEN cost_usd ELSE 0.0 END), 0.0) "
                    "FROM turn_usage GROUP BY member_name"
                )
            }
            members = [
                {
                    "name": name, "role": role, "lens": lens, "provider": prov, "model": mod,
                    "session_id": sid, "turns_used": turns, "session_cost_usd": float(scost),
                }
                for name, role, lens, prov, mod, sid, turns, scost in rconn.execute(
                    "SELECT name, role, verifier_lens, provider, model, session_id, turns_used, session_cost_usd "
                    "FROM members ORDER BY rowid"
                )
            ]

        cost_inflation = not (math.isfinite(meta_cost) and math.isfinite(turn_cost_sum))
        if abs(meta_cost - turn_cost_sum) > 1e-5:
            cost_inflation = True
        if hub_cost is not None and (not math.isfinite(float(hub_cost)) or abs(float(hub_cost) - meta_cost) > 1e-5):
            cost_inflation = True
        for m in members:
            scost = m["session_cost_usd"]
            m_sum = member_turn_costs.get(m["name"], 0.0)
            if not math.isfinite(scost) or scost < -1e-9:
                cost_inflation = True
            elif m["session_id"] is None and abs(scost) > 1e-9:
                cost_inflation = True
            elif scost > m_sum + 1e-5:
                cost_inflation = True

        run_state = meta_state if meta_state == hub_state else f"mismatch(run={meta_state},hub={hub_state})"
        return {
            "run_state": run_state,
            "base_sha": hub_base_sha,
            "run_root_path": run_root_path,
            "plan_review_turns": int(plan_turns),
            "decision_cards_total": max(len(cards), int(hub_cards)),
            "decision_cards": cards,
            "blind_council_rounds": len(rounds),
            "blind_council_passed": bool(rounds) and rounds[-1]["status"] == "passed",
            "council_rounds": rounds,
            "claude_cost_inflation_detected": cost_inflation,
            "cost_telemetry": {
                "run_meta_cost_usd": round(meta_cost, 6),
                "turn_usage_cost_usd": round(turn_cost_sum, 6),
                "hub_total_cost_usd": round(float(hub_cost), 6) if hub_cost is not None else None,
                "members_session_cost_usd": {m["name"]: round(m["session_cost_usd"], 6) for m in members},
            },
        }
    except (sqlite3.Error, json.JSONDecodeError, TypeError, ValueError) as exc:
        return {"error": f"failed reading smoke telemetry: {exc}"}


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


def _resolve_smoke_binary(binary_arg: Optional[str]) -> Path:
    if binary_arg:
        return _resolve_binary(binary_arg)
    exe = "swarm-runner.exe" if os.name == "nt" else "swarm-runner"
    debug_bin = REPO_ROOT / "target" / "debug" / exe
    if shutil.which("cargo", path=_env().get("PATH")) is not None:
        proc = _run_cmd(["cargo", "build", "-q", "-p", "swarm-cli"], cwd=REPO_ROOT, timeout=600)
        if proc.returncode != 0:
            raise ValueError(f"failed building target/debug/{exe}: {proc.stderr.strip() or proc.stdout.strip()}")
    if debug_bin.is_file():
        return debug_bin.resolve()
    return _resolve_binary(None)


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
    name: str, samples: List[float], lower_is_better: bool, unit: str,
    max_regression_pct: float, baseline_map: Dict[str, Tuple[float, float]],
) -> Dict[str, Any]:
    ordered = sorted(samples)
    n = len(ordered)
    med = float(statistics.median(ordered))
    mean = sum(ordered) / n
    entry: Dict[str, Any] = {
        "name": name, "unit": unit, "lower_is_better": lower_is_better, "trials": n,
        "median": med, "min": ordered[0], "max": ordered[-1], "p95": ordered[min(n - 1, max(0, math.ceil(0.95 * n) - 1))],
        "cv_pct": (statistics.stdev(ordered) / abs(mean)) * 100.0 if n > 1 and abs(mean) > 1e-12 else 0.0,
        "errors": 0, "max_regression_pct": max_regression_pct, "regressed": False,
    }
    if name in baseline_map:
        base_med, base_limit = baseline_map[name]
        entry["baseline_median"] = base_med
        if abs(base_med) > 1e-12:
            delta_pct = ((med - base_med) / abs(base_med)) * 100.0
            entry["delta_pct"] = delta_pct
            lim = base_limit if base_limit >= 0.0 else max_regression_pct
            entry["regressed"] = (delta_pct if lower_is_better else -delta_pct) > lim
    return entry


def _stop_process_group(proc: subprocess.Popen) -> None:
    """SIGINT, then SIGTERM, then SIGKILL to the whole process group (agent CLIs included);
    `taskkill /F /T` of the tree on Windows."""
    # Windows has no `signal.SIGKILL`; its branch below ignores `sig` anyway.
    kill = getattr(signal, "SIGKILL", signal.SIGTERM)
    for sig, wait in ((signal.SIGINT, GRACEFUL_STOP_TIMEOUT_SECS), (signal.SIGTERM, 5.0), (kill, 5.0)):
        if proc.poll() is not None:
            return
        try:
            if os.name != "nt":
                os.killpg(proc.pid, sig)
            else:
                # Windows has no process groups to signal: kill the whole tree.
                subprocess.run(
                    ["taskkill", "/F", "/T", "/PID", str(proc.pid)],
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                    check=False,
                )
            proc.wait(timeout=wait)
        except (ProcessLookupError, PermissionError, subprocess.TimeoutExpired):
            pass


@contextmanager
def _trial_root(canonical: str, trial_idx: int, keep_artifacts: Optional[Path]) -> Iterator[Path]:
    if keep_artifacts is None:
        with tempfile.TemporaryDirectory(prefix=f"eval_{canonical}_") as tmp_dir:
            yield Path(tmp_dir)
        return
    trial_dir = keep_artifacts.resolve() / f"{canonical}-trial-{trial_idx}"
    if trial_dir.exists() and any(trial_dir.iterdir()):
        raise RuntimeError(f"artifact directory is not empty: {trial_dir}")
    trial_dir.mkdir(parents=True, exist_ok=True)
    yield trial_dir


def _live_command(binary: Path, hub_home: Path, ws: Path, canonical: str, rigour: str, max_cost_usd: Optional[float]) -> List[str]:
    goal = (_case_dir(canonical) / "brief.md").read_text(encoding="utf-8")
    cmd = [str(binary), "--hub-home", str(hub_home), "run", "--repo", str(ws), "--goal", goal,
           "--title", f"eval {canonical}", "--rigour", rigour]
    if max_cost_usd is not None:
        cmd += ["--max-cost-usd", str(max_cost_usd)]
    return cmd + ["--wait", "--json"]


def _preserve_smoke_debug(smoke_root: Path, run_id: Optional[str]) -> Path:
    debug_dir = Path(tempfile.mkdtemp(prefix="swarm_smoke_failed_"))
    for name in ("swarm.stdout.log", "swarm.stderr.log"):
        src = smoke_root / name
        if src.is_file():
            shutil.copy2(src, debug_dir / name)
    hub_db = smoke_root / "hub-home" / "hub.db"
    if hub_db.is_file():
        shutil.copy2(hub_db, debug_dir / "hub.db")
    if run_id:
        run_db = smoke_root / "hub-home" / "runs" / run_id / "run.db"
        if run_db.is_file():
            shutil.copy2(run_db, debug_dir / "run.db")
    return debug_dir


def run_smoke_live(
    binary: Path, timeout_secs: int, max_cost_usd: Optional[float],
    out_path: Optional[Path], keep_artifacts: Optional[Path], as_json: bool,
) -> int:
    canonical = CASES["s1"]
    case_dir = _case_dir(canonical)
    if keep_artifacts is not None:
        smoke_root = keep_artifacts.resolve() / canonical
        if smoke_root.exists() and any(smoke_root.iterdir()):
            raise RuntimeError(f"artifact directory is not empty: {smoke_root}")
        smoke_root.mkdir(parents=True, exist_ok=True)
    else:
        smoke_root = Path(tempfile.mkdtemp(prefix="swarm_smoke_live_"))

    tmp_repo = smoke_root / "repo"
    tmp_hub = smoke_root / "hub-home"
    passed = False
    run_id: Optional[str] = None
    report: Dict[str, Any] = {"passed": False, "case": canonical, "binary": str(binary)}
    try:
        prepare_workspace("s1", tmp_repo)
        base_sha = _run_git(tmp_repo, ["rev-parse", "refs/heads/main"]).strip()
        report["base_sha"] = base_sha
        tmp_hub.mkdir(parents=True, exist_ok=True)

        brief = (case_dir / "brief.md").read_text(encoding="utf-8")
        cmd = [
            str(binary), "--hub-home", str(tmp_hub), "run",
            "--repo", str(tmp_repo), "--goal", brief, "--rigour", "standard",
        ]
        if max_cost_usd is not None:
            cmd += ["--max-cost-usd", str(max_cost_usd)]
        cmd += ["--wait", "--json"]

        timed_out = False
        start = time.monotonic()
        with (smoke_root / "swarm.stdout.log").open("w", encoding="utf-8") as out_f, (smoke_root / "swarm.stderr.log").open("w", encoding="utf-8") as err_f:
            proc = subprocess.Popen(
                cmd, cwd=str(tmp_repo), env=_env(), stdin=subprocess.DEVNULL,
                stdout=out_f, stderr=err_f, text=True, start_new_session=(os.name != "nt"),
            )
            try:
                proc.wait(timeout=timeout_secs)
            except subprocess.TimeoutExpired:
                timed_out = True
            finally:
                _stop_process_group(proc)

        report["wall_secs"] = round(time.monotonic() - start, 2)
        report["exit_code"] = proc.returncode
        report["timed_out"] = timed_out
        stdout = (smoke_root / "swarm.stdout.log").read_text(encoding="utf-8", errors="replace").strip()
        stderr_tail = (smoke_root / "swarm.stderr.log").read_text(encoding="utf-8", errors="replace").strip()[-1500:]
        if stderr_tail:
            report["stderr_tail"] = stderr_tail
        try:
            launched = json.loads(stdout.splitlines()[-1]) if stdout else {}
        except json.JSONDecodeError:
            launched = {}
        if isinstance(launched, dict) and launched.get("run_id"):
            run_id = str(launched["run_id"])
            report["run_id"] = run_id

        main_after = _run_git(tmp_repo, ["rev-parse", "refs/heads/main"]).strip()
        head_after = _run_git(tmp_repo, ["rev-parse", "HEAD"]).strip()
        dirty_after = _run_git(tmp_repo, ["status", "--porcelain"]).strip()
        repo_main_untouched = (main_after == base_sha and head_after == base_sha and dirty_after == "")
        report["repo_main_untouched"] = repo_main_untouched

        if timed_out:
            report["error"] = f"swarm-runner timed out after {timeout_secs}s"
        elif not run_id:
            report["error"] = f"swarm-runner exited {proc.returncode} without emitting a run_id"
        else:
            db_tel = _read_smoke_db_telemetry(tmp_hub, run_id)
            if "error" in db_tel:
                report["error"] = db_tel["error"]
            else:
                report.update(
                    run_state=db_tel["run_state"],
                    plan_review_turns=db_tel["plan_review_turns"],
                    decision_cards_total=db_tel["decision_cards_total"],
                    decision_cards=db_tel["decision_cards"],
                    blind_council_rounds=db_tel["blind_council_rounds"],
                    blind_council_passed=db_tel["blind_council_passed"],
                    council_rounds=db_tel["council_rounds"],
                    claude_cost_inflation_detected=db_tel["claude_cost_inflation_detected"],
                    cost_telemetry=db_tel["cost_telemetry"],
                )
                run_root = Path(db_tel.get("run_root_path") or "")
                run_root_checks_ok = False
                hidden_grade_ok = False
                if run_root.is_dir():
                    c_proc = _run_cmd([sys.executable, "-B", "scripts/verify_contract.py", "--base", base_sha], cwd=run_root)
                    sh_bin = "/bin/sh" if Path("/bin/sh").is_file() else shutil.which("sh")
                    jig_ok = True
                    if sh_bin is not None:
                        jig_ok = _run_cmd([sh_bin, str(SWIFT_JIG_CHECK), "--mode", "fast", str(run_root)], cwd=run_root).returncode == 0
                    run_root_checks_ok = c_proc.returncode == 0 and jig_ok
                    g_code, graded, g_err = _run_grader_json(case_dir, ["--workspace", str(run_root)])
                    hidden_grade_ok = _passed(g_code, graded)
                    report["grade"] = graded if graded is not None else {"error": g_err}
                else:
                    report["error"] = f"missing run-root directory: {run_root}"
                report["run_root_checks_passed"] = run_root_checks_ok
                report["hidden_grade_passed"] = hidden_grade_ok

                assertions = {
                    "exit_zero": proc.returncode == 0 and not timed_out,
                    "run_state_completed": report.get("run_state") == "completed",
                    "plan_review_turns_ge_1": int(report.get("plan_review_turns", 0)) >= 1,
                    "decision_cards_zero": report.get("decision_cards_total") == 0,
                    "blind_council_rounds_ge_1": int(report.get("blind_council_rounds", 0)) >= 1,
                    "blind_council_passed": report.get("blind_council_passed") is True,
                    "no_claude_cost_inflation": report.get("claude_cost_inflation_detected") is False,
                    "repo_main_untouched": repo_main_untouched is True,
                    "run_root_checks_passed": run_root_checks_ok is True,
                    "hidden_grade_passed": hidden_grade_ok is True,
                }
                report["assertions"] = assertions
                passed = all(assertions.values())
                report["passed"] = passed
    finally:
        if keep_artifacts is not None:
            report["artifact_dir"] = str(smoke_root)
        else:
            if not passed:
                debug_dir = _preserve_smoke_debug(smoke_root, run_id)
                report["debug_dir"] = str(debug_dir)
            shutil.rmtree(smoke_root, ignore_errors=True)

    if out_path is not None:
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    if as_json:
        sys.stdout.write(json.dumps(report, indent=2) + "\n")
    else:
        sys.stdout.write(
            f"[{'PASS' if passed else 'FAIL'}] live smoke ({canonical}): "
            f"state={report.get('run_state')} plan_review={report.get('plan_review_turns')} "
            f"cards={report.get('decision_cards_total')} council={report.get('blind_council_rounds')} "
            f"wall={report.get('wall_secs')}s\n"
        )
        if not passed:
            failed_keys = [k for k, v in report.get("assertions", {}).items() if not v]
            if report.get("error"):
                sys.stdout.write(f"  error: {report['error']}\n")
            if failed_keys:
                sys.stdout.write(f"  failed assertions: {', '.join(failed_keys)}\n")
            if report.get("debug_dir"):
                sys.stdout.write(f"  preserved debug logs/db: {report['debug_dir']}\n")
    return 0 if passed else 1


def _run_live_trial(
    canonical: str, trial_idx: int, binary: Path, rigour: str,
    max_cost_usd: Optional[float], keep_artifacts: Optional[Path],
) -> Tuple[Dict[str, Any], Optional[Dict[str, Any]]]:
    rec: Dict[str, Any] = {"case": canonical, "trial": trial_idx, "status": "error"}
    if canonical not in LIVE_CASES:
        rec["error"] = C1_LIVE_UNSUPPORTED
        return rec, None
    case_dir = _case_dir(canonical)
    with _trial_root(canonical, trial_idx, keep_artifacts) as root:
        if keep_artifacts is not None:
            rec["artifact_dir"] = str(root)
        ws = prepare_workspace(canonical, root / "workspace")
        hub_home = root / "hub-home"
        hub_home.mkdir()
        start = time.monotonic()
        with (root / "swarm.stdout.log").open("w", encoding="utf-8") as out_f, (root / "swarm.stderr.log").open("w", encoding="utf-8") as err_f:
            proc = subprocess.Popen(
                _live_command(binary, hub_home, ws, canonical, rigour, max_cost_usd), cwd=str(ws), env=_env(),
                stdin=subprocess.DEVNULL, stdout=out_f, stderr=err_f, text=True, start_new_session=(os.name != "nt"),
            )
            try:
                proc.wait(timeout=LIVE_RUN_TIMEOUT_SECS)
            except subprocess.TimeoutExpired:
                rec["timed_out"] = True
            finally:
                _stop_process_group(proc)
        rec["wall_secs"] = round(time.monotonic() - start, 2)
        rec["exit_code"] = proc.returncode
        stdout = (root / "swarm.stdout.log").read_text(encoding="utf-8", errors="replace").strip()
        rec["stderr_tail"] = (root / "swarm.stderr.log").read_text(encoding="utf-8", errors="replace").strip()[-1000:]
        if rec.get("timed_out"):
            rec["error"] = f"swarm-runner did not finish within {LIVE_RUN_TIMEOUT_SECS}s"
            return rec, None
        try:
            launched = json.loads(stdout.splitlines()[-1]) if stdout else {}
        except json.JSONDecodeError:
            launched = {}
        run_id = launched.get("run_id") if isinstance(launched, dict) else None
        if proc.returncode != 0 or not run_id:
            rec["error"] = f"swarm-runner run exited {proc.returncode} without a run id (see stderr_tail; is an agent CLI installed and signed in?)"
            return rec, None
        tel = read_v2_telemetry(hub_home, str(run_id))
        rec["run"] = tel
        if "error" in tel:
            rec["error"] = tel["error"]
            return rec, None
        run_root = Path(tel.get("run_root_path") or "")
        if not run_root.is_dir():
            rec["error"] = f"run-root {run_root} is missing; nothing to grade"
            return rec, None
        extra = ["--workspace", str(run_root)]
        if canonical == CASES["e1"]:
            extra += ["--run-db", str(hub_home / "runs" / str(run_id) / "run.db")]
        g_code, graded, err_text = _run_grader_json(case_dir, extra)
        if graded is None or g_code == 2:
            rec["error"] = (graded or {}).get("error") or err_text or f"grader failed with exit {g_code}"
            return rec, None
        rec.update(status="ok", result=graded)
        short = next(k for k, v in CASES.items() if v == canonical)
        graded.setdefault("baseline_compatible_metrics", []).extend(
            {"name": f"{short}_{name}", "unit": unit, "median": float(value), "lower_is_better": True, "max_regression_pct": 50.0}
            for name, unit, value in (
                ("wall_secs", "s", rec["wall_secs"]),
                ("total_tokens", "tokens", tel["input_tokens"] + tel["output_tokens"]),
                ("cost_usd", "usd", tel["cost_usd"]),
            )
            if value is not None
        )
        return rec, graded


def run_live_evals(
    case_arg: str, trials: int, binary: Path, rigour: str, max_cost_usd: Optional[float],
    baseline_path: Optional[Path], out_path: Optional[Path], keep_artifacts: Optional[Path], as_json: bool,
) -> int:
    selected = list(ALL_BENCH_CASES) if case_arg == "all" else [_canonical(case_arg)]
    baseline_map = _load_baseline_map(baseline_path) if baseline_path else {}
    samples: Dict[str, List[float]] = {}
    meta: Dict[str, Tuple[bool, str, float]] = {}
    results: List[Dict[str, Any]] = []
    errors = 0
    for canonical in selected:
        for trial_idx in range(1, trials + 1):
            record, graded = _run_live_trial(canonical, trial_idx, binary, rigour, max_cost_usd, keep_artifacts)
            results.append(record)
            if graded is None:
                errors += 1
                continue
            for m in graded.get("baseline_compatible_metrics", []):
                if isinstance(m, dict) and "name" in m and "median" in m:
                    samples.setdefault(str(m["name"]), []).append(float(m["median"]))
                    meta[str(m["name"])] = (bool(m.get("lower_is_better")), str(m.get("unit", "rate")), float(m.get("max_regression_pct", 0.0)))
    metrics = [_aggregate_metric(k, v, meta[k][0], meta[k][1], meta[k][2], baseline_map) for k, v in sorted(samples.items())]
    regressed = any(m["regressed"] for m in metrics)
    payload: Dict[str, Any] = {
        "trials": trials, "errors": errors, "regressed": regressed, "metrics": metrics,
        "explain": {
            "workload": f"live golden evals ({', '.join(selected)}) at rigour={rigour}",
            "dominant_limiter": "live agent turns and blind council latency",
            "measurement_hygiene": "fresh fixture git repo and throwaway --hub-home per trial; hidden graders run on a copy of the run-root",
        },
        "results": results,
    }
    if out_path is not None:
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
    if as_json:
        sys.stdout.write(json.dumps(payload, indent=2) + "\n")
    else:
        status = "REGRESSED" if regressed else ("ERROR" if errors else "OK")
        sys.stdout.write(f"[{status}] live golden evals: cases={','.join(selected)} trials={trials} errors={errors}\n")
        for r in results:
            if r["status"] != "ok":
                sys.stdout.write(f"  - {r['case']} #{r['trial']}: {r.get('error')}\n")
    return 0 if (errors == 0 and not regressed) else 1


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="On-demand golden eval suite and live smoke runner for swarm-runner v2.")
    parser.add_argument("--verify-fixtures", action="store_true", help="$0 deterministic check of fixtures, controls and hidden graders (no LLM calls).")
    parser.add_argument("--smoke-live", action="store_true", help="Run the live multi-language Batch Council smoke test (s1-live-smoke-multilang).")
    parser.add_argument("--smoke-timeout", type=int, default=SMOKE_LIVE_TIMEOUT_SECS, help=f"Timeout in seconds for --smoke-live (default: {SMOKE_LIVE_TIMEOUT_SECS}).")
    parser.add_argument("--prepare-workspace", nargs=2, metavar=("CASE", "DEST"), help="Materialize the clean grader-free git workspace for CASE at DEST.")
    parser.add_argument("--case", default=None, help="Live case: e1, c1, f1, f2, s1, or all (= golden bench set: e1, f1, f2).")
    parser.add_argument("--trials", type=int, default=1, help="Live trials per case (>= 1).")
    parser.add_argument("--binary", default=None, help="Path to swarm-runner v2 binary (--smoke-live defaults to building/using target/debug/swarm-runner).")
    parser.add_argument("--rigour", default="standard", choices=("tweak", "fast", "standard", "formal"), help="Rigour for --case live runs.")
    parser.add_argument("--max-cost-usd", type=float, default=None, help="Per-run cost cap passed to swarm-runner run.")
    parser.add_argument("--baseline", default=None, help=".swarm/bench-compatible JSON from an earlier run, for A/B regression checks.")
    parser.add_argument("--out", default=None, help="Write the JSON report here.")
    parser.add_argument("--keep-artifacts", default=None, help="Keep workspace, Hub home and logs under this directory.")
    parser.add_argument("--json", action="store_true", help="Emit JSON to stdout.")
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
            sys.stdout.write(json.dumps({"case": _canonical(case_key), "workspace": str(dest)}) + "\n")
        return 0
    if args.verify_fixtures:
        return run_verify_fixtures(as_json=args.json)
    if args.smoke_live:
        if args.smoke_timeout < 1:
            return _die(f"--smoke-timeout must be >= 1 (got {args.smoke_timeout})")
        try:
            binary = _resolve_smoke_binary(args.binary)
            return run_smoke_live(
                binary, args.smoke_timeout, args.max_cost_usd,
                Path(args.out) if args.out else None,
                Path(args.keep_artifacts) if args.keep_artifacts else None,
                args.json,
            )
        except (ValueError, RuntimeError, OSError) as exc:
            return _die(str(exc))
    if args.case is None:
        return _die(f"specify --verify-fixtures, --smoke-live, --prepare-workspace, or --case ({'|'.join(CASES)}|all)")
    case_norm = args.case.strip().lower()
    if case_norm != "all" and case_norm not in CASE_ALIASES:
        return _die(f"invalid --case '{args.case}' (expected {', '.join(CASES)}, or all)")
    if case_norm != "all" and CASE_ALIASES[case_norm] not in LIVE_CASES:
        return _die(C1_LIVE_UNSUPPORTED)
    if args.trials < 1:
        return _die(f"--trials must be >= 1 (got {args.trials})")
    try:
        binary = _resolve_binary(args.binary)
        baseline_path = Path(args.baseline) if args.baseline else None
        if baseline_path is not None:
            _load_baseline_map(baseline_path)
    except (ValueError, json.JSONDecodeError, OSError) as exc:
        return _die(str(exc))
    return run_live_evals(
        case_norm, args.trials, binary, args.rigour, args.max_cost_usd, baseline_path,
        Path(args.out) if args.out else None, Path(args.keep_artifacts) if args.keep_artifacts else None, args.json,
    )


if __name__ == "__main__":
    raise SystemExit(main())
