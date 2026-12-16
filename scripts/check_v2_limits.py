#!/usr/bin/env python3
"""Enforce v2 anti-bloat, crate-purity, and test-hygiene limits."""

from __future__ import annotations

import pathlib
import re
import sys

MAX_FILE_LINES = 500

FORBIDDEN_CORE_CRATES = (
    "tokio",
    "rusqlite",
    "reqwest",
    "axum",
    "clap",
    "tower",
    "ignore",
    "win32job",
    "tauri",
)

FORBIDDEN_CORE_STD_PATHS = (
    "std::fs",
    "std::process",
    "std::net",
    "std::env",
    "std::thread",
)

FORBIDDEN_TEST_PREFIXES = (
    "audit_t",
    "pdd_t",
    "pdd_gh",
    "pr_",
)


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


def count_lines(path: pathlib.Path) -> int:
    with path.open("r", encoding="utf-8") as handle:
        return sum(1 for _ in handle)


def main() -> int:
    root = pathlib.Path(__file__).resolve().parent.parent
    errors: list[str] = []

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
        if lines > MAX_FILE_LINES:
            rel = path.relative_to(root)
            errors.append(
                f"file line limit exceeded ({lines} > {MAX_FILE_LINES}): {rel}"
            )

    core_cargo = root / "crates" / "swarm-core" / "Cargo.toml"
    if not core_cargo.is_file():
        errors.append("missing crates/swarm-core/Cargo.toml")
    else:
        cargo_text = core_cargo.read_text(encoding="utf-8")
        for crate_name in FORBIDDEN_CORE_CRATES:
            if re.search(rf"(?<![A-Za-z0-9_-]){re.escape(crate_name)}(?![A-Za-z0-9_-])", cargo_text):
                errors.append(
                    f"crates/swarm-core/Cargo.toml references forbidden crate '{crate_name}'"
                )

    core_src = root / "crates" / "swarm-core" / "src"
    if not core_src.is_dir():
        errors.append("missing crates/swarm-core/src/")
    else:
        for rs_file in sorted(core_src.rglob("*.rs")):
            text = rs_file.read_text(encoding="utf-8")
            rel = rs_file.relative_to(root)
            for std_path in FORBIDDEN_CORE_STD_PATHS:
                if std_path in text:
                    errors.append(
                        f"pure core violation in {rel}: contains forbidden path '{std_path}'"
                    )

    crates_dir = root / "crates"
    if crates_dir.is_dir():
        for tests_dir in sorted(crates_dir.glob("*/tests")):
            if not tests_dir.is_dir():
                continue
            for test_file in sorted(tests_dir.rglob("*.rs")):
                stem = test_file.stem
                if stem.startswith(FORBIDDEN_TEST_PREFIXES):
                    rel = test_file.relative_to(root)
                    errors.append(
                        f"ticket-named test file forbidden ({rel}); name tests by subsystem"
                    )

    largest_rel = largest_path.relative_to(root) if largest_path else pathlib.Path("-")
    print(
        f"check_v2_limits: {len(files)} files, {total_loc} LOC total, "
        f"largest: {largest_rel} ({largest_lines} LOC)"
    )

    if errors:
        for err in errors:
            print(f"ERROR: {err}", file=sys.stderr)
        return 1

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
