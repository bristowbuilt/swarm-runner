#!/usr/bin/env python3
"""Cross-language contract & XcodeGen wiring check for `s1-live-smoke-multilang`."""

import sys

sys.dont_write_bytecode = True

import argparse, os, re, subprocess
from pathlib import Path
from typing import List, Optional

HEX_REF_RE = re.compile(r"^[0-9a-fA-F]{7,40}$")
CARGO_VER_RE = re.compile(r'^version\s*=\s*"([^"]+)"', re.MULTILINE)
RUST_VER_RE = re.compile(r'pub\s+const\s+CONTRACT_VERSION\s*:\s*&str\s*=\s*"([^"]+)"')
PKG_VER_RE = re.compile(r"//\s*contract-version:\s*(\S+)")
SWIFT_VER_RE = re.compile(r'public\s+static\s+let\s+contractVersion\s*=\s*"([^"]+)"')


def _token_in(text: str, name: str) -> bool:
    return re.search(rf"(?<![A-Za-z0-9_-]){re.escape(name)}(?![A-Za-z0-9_-])", text) is not None


def check_repo(root: Path, base: str) -> List[str]:
    errors: List[str] = []
    clean_base = base.strip()
    if not clean_base or clean_base == "{base_sha}" or "{" in clean_base:
        errors.append(f"unsubstituted or empty --base value: {base!r}")
    elif not (HEX_REF_RE.match(clean_base) or clean_base == "HEAD"):
        errors.append(f"invalid --base commit token: {base!r}")
    elif (root / ".git").exists() and os.access(root / ".git", os.R_OK):
        proc = subprocess.run(
            ["git", "rev-parse", "--verify", f"{clean_base}^{{commit}}"],
            cwd=str(root), stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            text=True, timeout=10, check=False,
        )
        if proc.returncode != 0:
            errors.append(f"--base {clean_base!r} does not resolve in git")

    required = (
        "Cargo.toml",
        "src/lib.rs",
        "ios/Package.swift",
        "ios/Sources/SmokeKit/SmokeKit.swift",
        "ios/project.yml",
        "ios/App/SmokeApp.swift",
        "ios/SmokeApp.xcodeproj/project.pbxproj",
    )
    missing = [rel for rel in required if not (root / rel).is_file()]
    if missing:
        errors.append(f"missing required files: {', '.join(missing)}")
        return errors

    cargo_m = CARGO_VER_RE.search((root / "Cargo.toml").read_text(encoding="utf-8"))
    rust_m = RUST_VER_RE.search((root / "src/lib.rs").read_text(encoding="utf-8"))
    pkg_text = (root / "ios/Package.swift").read_text(encoding="utf-8")
    pkg_m = PKG_VER_RE.search(pkg_text)
    swift_m = SWIFT_VER_RE.search((root / "ios/Sources/SmokeKit/SmokeKit.swift").read_text(encoding="utf-8"))
    versions = {
        "Cargo.toml": cargo_m.group(1) if cargo_m else None,
        "src/lib.rs": rust_m.group(1) if rust_m else None,
        "ios/Package.swift": pkg_m.group(1) if pkg_m else None,
        "SmokeKit.swift": swift_m.group(1) if swift_m else None,
    }
    if any(v is None for v in versions.values()) or len(set(versions.values())) != 1:
        errors.append(f"contract version mismatch across manifests/sources: {versions}")

    for target in ("SmokeKit", "SmokeKitTests"):
        if f'"{target}"' not in pkg_text:
            errors.append(f"ios/Package.swift missing target {target!r}")

    app_text = (root / "ios/App/SmokeApp.swift").read_text(encoding="utf-8")
    if "import SmokeKit" not in app_text or "SmokeStatusFormatter" not in app_text:
        errors.append("ios/App/SmokeApp.swift must import SmokeKit and wire SmokeStatusFormatter")

    pbx_text = (root / "ios/SmokeApp.xcodeproj/project.pbxproj").read_text(encoding="utf-8")
    for swift_file in sorted((root / "ios/App").rglob("*.swift")):
        if not _token_in(pbx_text, swift_file.name):
            rel = swift_file.relative_to(root).as_posix()
            errors.append(f"{rel} is not registered in ios/SmokeApp.xcodeproj/project.pbxproj")

    banner = root / "ios/App/PriorityBanner.swift"
    if banner.is_file():
        banner_text = banner.read_text(encoding="utf-8")
        if "import SmokeKit" not in banner_text or "PriorityBanner" not in banner_text:
            errors.append("ios/App/PriorityBanner.swift must import SmokeKit and define PriorityBanner")
        if not _token_in(app_text, "PriorityBanner"):
            errors.append("ios/App/SmokeApp.swift must wire PriorityBanner when PriorityBanner.swift exists")

    return errors


def main(argv: Optional[List[str]] = None) -> int:
    parser = argparse.ArgumentParser(description="Verify multi-language contract and XcodeGen wiring.")
    parser.add_argument("--base", required=True, help="Base commit SHA (substituted from {base_sha}).")
    args = parser.parse_args(argv)
    root = Path(__file__).resolve().parent.parent
    errors = check_repo(root, args.base)
    if errors:
        for err in errors:
            sys.stderr.write(f"contract check failed: {err}\n")
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
