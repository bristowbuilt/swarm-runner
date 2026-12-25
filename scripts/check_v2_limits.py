#!/usr/bin/env python3
"""Enforce v2 anti-bloat, crate-purity, and test-hygiene limits."""

from __future__ import annotations

import pathlib
import re
import sys
import tomllib

HARD_CAP_MAX_LINES = 800
ALLOWED_CORE_DEPS = frozenset({"serde", "thiserror"})
FORBIDDEN_CORE_STD_MODULES = ("fs", "process", "net", "env", "thread", "io", "os", "time")
FORBIDDEN_TEST_PREFIXES = ("audit_t", "pdd_t", "pdd_gh")
FORBIDDEN_TEST_PR_RE = re.compile(r"^pr\d+")
# Comments and string/char literals, leftmost-first so `//` inside a string or `"`
# inside a comment is handled correctly.
COMMENT_OR_LITERAL_RE = re.compile(
    r"/\*.*?\*/"
    r"|//[^\n]*"
    r'|(?<![A-Za-z0-9_])b?r(?P<hashes>#*)".*?"(?P=hashes)'
    r'|"(?:\\.|[^"\\])*"'
    r"|'(?:\\.|[^'\\])'",
    re.DOTALL,
)
STD_DIRECT_RE = re.compile(
    rf"\bstd\s*::\s*(?:{'|'.join(FORBIDDEN_CORE_STD_MODULES)})\b"
)
STD_GROUP_START_RE = re.compile(r"\bstd\s*::\s*\{")
STD_ALIAS_RE = re.compile(r"\bstd\s+as\b")


def read_ratchet(root: pathlib.Path, errors: list[str]) -> dict:
    swarm_toml = root / ".swarm.toml"
    if not swarm_toml.is_file():
        errors.append("missing .swarm.toml")
        return {}
    return tomllib.loads(swarm_toml.read_text(encoding="utf-8")).get("ratchet", {})


def read_max_file_lines(ratchet: dict, errors: list[str]) -> int:
    val = ratchet.get("max_file_lines")
    if not isinstance(val, int) or val <= 0 or val > HARD_CAP_MAX_LINES:
        errors.append(
            f".swarm.toml [ratchet].max_file_lines must be an integer in 1..={HARD_CAP_MAX_LINES} (got {val!r})"
        )
        return HARD_CAP_MAX_LINES
    return val


def iter_checked_files(root: pathlib.Path, exclude_dirs: list[str]) -> list[pathlib.Path]:
    excluded = [pathlib.PurePosixPath(d.strip("/")).parts for d in exclude_dirs]
    files: list[pathlib.Path] = []
    for base_name in ("crates", "ui/src"):
        base = root / base_name
        if not base.exists():
            continue
        for path in sorted(base.rglob("*")):
            parts = path.relative_to(root).parts
            if any(parts[: len(ex)] == ex for ex in excluded):
                continue
            if path.is_file() and path.suffix in {".rs", ".ts", ".tsx"}:
                files.append(path)
    return files


def strip_rust_comments_and_literals(text: str) -> str:
    return COMMENT_OR_LITERAL_RE.sub(" ", text)


def std_group_items(code: str):
    """Yields top-level items of every `std::{...}` group, e.g. `fs`, `collections::{A, B}`."""
    for match in STD_GROUP_START_RE.finditer(code):
        depth, item_start = 1, match.end()
        for idx in range(match.end(), len(code)):
            ch = code[idx]
            if ch == "{":
                depth += 1
            elif ch == "}":
                depth -= 1
                if depth == 0:
                    yield code[item_start:idx].strip()
                    break
            elif ch == "," and depth == 1:
                yield code[item_start:idx].strip()
                item_start = idx + 1


def forbidden_std_use(code: str) -> str | None:
    if STD_DIRECT_RE.search(code):
        return "references forbidden std I/O/runtime module"
    if STD_ALIAS_RE.search(code):
        return "aliases `std` (forbidden: hides std module paths from this check)"
    for item in std_group_items(code):
        head = re.split(r"\s*::\s*|\s+|\{", item, maxsplit=1)[0]
        if head in FORBIDDEN_CORE_STD_MODULES:
            return "references forbidden std I/O/runtime module"
        if re.match(r"self\s+as\b", item):
            return "aliases `std` (forbidden: hides std module paths from this check)"
    return None


def disallowed_core_deps(cargo_data: dict) -> list[str]:
    tables = [cargo_data.get("dependencies", {}), cargo_data.get("build-dependencies", {})]
    for target in cargo_data.get("target", {}).values():
        tables.append(target.get("dependencies", {}))
        tables.append(target.get("build-dependencies", {}))
    deps = {name for table in tables for name in table}
    return sorted(deps - ALLOWED_CORE_DEPS)


def count_lines(path: pathlib.Path) -> int:
    with path.open("r", encoding="utf-8") as handle:
        return sum(1 for _ in handle)


def main() -> int:
    root = pathlib.Path(__file__).resolve().parent.parent
    errors: list[str] = []
    ratchet = read_ratchet(root, errors)
    max_lines = read_max_file_lines(ratchet, errors)

    files = iter_checked_files(root, ratchet.get("exclude_dirs", []))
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
        extra = disallowed_core_deps(cargo_data)
        if extra:
            errors.append(
                f"crates/swarm-core/Cargo.toml has disallowed dependencies: {', '.join(extra)}"
            )

    core_src = root / "crates" / "swarm-core" / "src"
    if not core_src.is_dir():
        errors.append("missing crates/swarm-core/src/")
    else:
        for rs_file in sorted(core_src.rglob("*.rs")):
            code = strip_rust_comments_and_literals(rs_file.read_text(encoding="utf-8"))
            rel = rs_file.relative_to(root)
            violation = forbidden_std_use(code)
            if violation:
                errors.append(f"pure core violation in {rel}: {violation}")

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
