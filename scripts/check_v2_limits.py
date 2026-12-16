#!/usr/bin/env python3
"""Enforce v2 anti-bloat, crate-purity, and test-hygiene limits."""

from __future__ import annotations

import pathlib
import re
import sys
import tomllib

HARD_CAP_MAX_LINES = 500
ALLOWED_CORE_DEPS = frozenset({"serde", "thiserror"})
FORBIDDEN_CORE_STD_MODULES = ("fs", "process", "net", "env", "thread", "io", "os", "time")
FORBIDDEN_TEST_PREFIXES = ("audit_t", "pdd_t", "pdd_gh")
FORBIDDEN_TEST_PR_RE = re.compile(r"^pr\d+")
BLOCK_COMMENT_RE = re.compile(r"/\*.*?\*/", re.DOTALL)
LINE_COMMENT_RE = re.compile(r"//[^\n]*")
STD_DIRECT_RE = re.compile(
    rf"\bstd::(?:{'|'.join(FORBIDDEN_CORE_STD_MODULES)})\b"
)
STD_GROUPED_RE = re.compile(
    rf"\bstd::\{{[^}}]*\b(?:{'|'.join(FORBIDDEN_CORE_STD_MODULES)})\b"
)


def read_max_file_lines(root: pathlib.Path, errors: list[str]) -> int:
    swarm_toml = root / ".swarm.toml"
    if not swarm_toml.is_file():
        errors.append("missing .swarm.toml")
        return HARD_CAP_MAX_LINES
    data = tomllib.loads(swarm_toml.read_text(encoding="utf-8"))
    val = data.get("ratchet", {}).get("max_file_lines")
    if not isinstance(val, int) or val <= 0 or val > HARD_CAP_MAX_LINES:
        errors.append(
            f".swarm.toml [ratchet].max_file_lines must be an integer in 1..={HARD_CAP_MAX_LINES} (got {val!r})"
        )
        return HARD_CAP_MAX_LINES
    return val


def iter_checked_files(root: pathlib.Path) -> list[pathlib.Path]:
    files: list[pathlib.Path] = []
    for base_name in ("crates", "ui/src"):
        base = root / base_name
        if not base.exists():
            continue
        for path in sorted(base.rglob("*")):
            if path.is_file() and path.suffix in {".rs", ".ts", ".tsx"}:
                files.append(path)
    return files


def strip_rust_comments(text: str) -> str:
    no_blocks = BLOCK_COMMENT_RE.sub("", text)
    return LINE_COMMENT_RE.sub("", no_blocks)


def count_lines(path: pathlib.Path) -> int:
    with path.open("r", encoding="utf-8") as handle:
        return sum(1 for _ in handle)


def main() -> int:
    root = pathlib.Path(__file__).resolve().parent.parent
    errors: list[str] = []
    max_lines = read_max_file_lines(root, errors)

    files = iter_checked_files(root)
    if not files:
        print("check_v2_limits: no files found under crates/ or ui/src/", file=sys.stderr)
        return 1

    total_loc = 0
    largest_path: pathlib.Path | None = None
    largest_lines = 0

    for path in files:
        lines = count_lines(path)
        total_loc += lines
        if lines > largest_lines:
            largest_lines = lines
            largest_path = path
        if lines > max_lines:
            rel = path.relative_to(root)
            errors.append(f"file line limit exceeded ({lines} > {max_lines}): {rel}")

    core_cargo = root / "crates" / "swarm-core" / "Cargo.toml"
    if not core_cargo.is_file():
        errors.append("missing crates/swarm-core/Cargo.toml")
    else:
        cargo_data = tomllib.loads(core_cargo.read_text(encoding="utf-8"))
        deps = set(cargo_data.get("dependencies", {}).keys())
        extra = sorted(deps - ALLOWED_CORE_DEPS)
        if extra:
            errors.append(
                f"crates/swarm-core/Cargo.toml has disallowed dependencies: {', '.join(extra)}"
            )

    core_src = root / "crates" / "swarm-core" / "src"
    if not core_src.is_dir():
        errors.append("missing crates/swarm-core/src/")
    else:
        for rs_file in sorted(core_src.rglob("*.rs")):
            code = strip_rust_comments(rs_file.read_text(encoding="utf-8"))
            rel = rs_file.relative_to(root)
            if STD_DIRECT_RE.search(code) or STD_GROUPED_RE.search(code):
                errors.append(
                    f"pure core violation in {rel}: references forbidden std I/O/runtime module"
                )

    crates_dir = root / "crates"
    if crates_dir.is_dir():
        for tests_dir in sorted(crates_dir.glob("*/tests")):
            if not tests_dir.is_dir():
                continue
            for test_file in sorted(tests_dir.rglob("*.rs")):
                stem = test_file.stem
                if stem.startswith(FORBIDDEN_TEST_PREFIXES) or FORBIDDEN_TEST_PR_RE.match(stem):
                    rel = test_file.relative_to(root)
                    errors.append(
                        f"ticket-named test file forbidden ({rel}); name tests by subsystem"
                    )

    largest_rel = largest_path.relative_to(root) if largest_path else pathlib.Path("-")
    print(
        f"check_v2_limits: {len(files)} files, {total_loc} LOC total, "
        f"largest: {largest_rel} ({largest_lines} LOC, limit {max_lines})"
    )

    if errors:
        for err in errors:
            print(f"ERROR: {err}", file=sys.stderr)
        return 1

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
