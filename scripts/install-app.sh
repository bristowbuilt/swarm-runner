#!/usr/bin/env bash
set -euo pipefail

# Build and package Swarm Runner.app on macOS using only cargo + standard macOS tools
# (zero cargo-tauri or jq required).

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd -P)"

MANIFEST_PATH="$REPO_ROOT/desktop/Cargo.toml"
ICON_PATH="$REPO_ROOT/desktop/icons/icon.icns"
BINARY_NAME="swarm-runner-desktop"
BINARY_PATH="$REPO_ROOT/desktop/target/release/$BINARY_NAME"
BUNDLE_DIR="$REPO_ROOT/desktop/target/release/bundle/macos"
APP_NAME="Swarm Runner.app"
APP_BUNDLE="$BUNDLE_DIR/$APP_NAME"
INSTALL_DEST="/Applications/$APP_NAME"

NO_INSTALL=0
NO_SERVICE_REFRESH=0

usage() {
  cat <<'EOF'
Usage: scripts/install-app.sh [OPTIONS]

Build Swarm Runner.app from desktop/Cargo.toml using only cargo and standard
macOS tools (plutil, codesign, ditto/cp) — no cargo-tauri or jq required.

Options:
  --no-install          Build, assemble, validate, and sign the .app bundle locally
                        without copying to /Applications or touching launchd.
  --no-service-refresh  Install /Applications/Swarm Runner.app without running
                        `service install` / `launchctl bootout` (used by in-app
                        self-update so the running daemon does not bootout itself).
  -h, --help            Show this help message and exit 0.

Environment variables:
  APPLE_SIGNING_IDENTITY  Signing identity passed to `codesign --sign`. By default on
                          macOS, auto-detects the first valid "Developer ID Application"
                          or fallback "Apple Development" identity from the keychain so
                          macOS permissions survive rebuilds. Set to `-` to force
                          ad-hoc signing.

Exit codes:
  0  Success
  1  Build, bundle assembly, or validation failure
  2  Invalid arguments, unsupported host OS for install, or missing tool/file
EOF
}

die() {
  local code="$1"
  shift
  printf 'error: %s\n' "$*" >&2
  exit "$code"
}

xml_escape() {
  printf '%s' "$1" | awk '{
    gsub(/&/, "\\&amp;")
    gsub(/</, "\\&lt;")
    gsub(/>/, "\\&gt;")
    gsub(/"/, "\\&quot;")
    gsub(/\047/, "\\&apos;")
    printf "%s", $0
  }'
}

parse_package_version() {
  local manifest="$1"
  awk '
    /^\[package\][[:space:]]*$/ { in_pkg = 1; next }
    /^\[/ { if (in_pkg) exit }
    in_pkg && /^[[:space:]]*version[[:space:]]*=/ {
      sub(/^[^=]*=[[:space:]]*"/, "")
      sub(/".*$/, "")
      print
      exit
    }
  ' "$manifest"
}

detect_signing_identity() {
  if [[ "${APPLE_SIGNING_IDENTITY:-}" == "-" ]]; then
    return 0
  fi
  if [[ -n "${APPLE_SIGNING_IDENTITY:-}" ]]; then
    printf '%s\n' "$APPLE_SIGNING_IDENTITY"
    return 0
  fi
  if ! command -v security >/dev/null 2>&1; then
    return 0
  fi
  (security find-identity -v -p codesigning 2>/dev/null || true) | awk '
    /CSSMERR_/ { next }
    /"Developer ID Application:/ && length($2) == 40 && $2 ~ /^[0-9A-Fa-f]+$/ && !dev_id {
      dev_id = $2
    }
    /"Apple Development:/ && length($2) == 40 && $2 ~ /^[0-9A-Fa-f]+$/ && !apple_dev {
      apple_dev = $2
    }
    END {
      if (dev_id != "") print dev_id
      else if (apple_dev != "") print apple_dev
    }
  '
}

while (($# > 0)); do
  case "$1" in
    --no-install)
      NO_INSTALL=1
      shift
      ;;
    --no-service-refresh)
      NO_SERVICE_REFRESH=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      printf 'error: unknown argument: %s\n\n' "$1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

command -v cargo >/dev/null 2>&1 || die 2 "cargo not found in PATH; install Rust from https://rustup.rs"
[[ -f "$MANIFEST_PATH" ]] || die 2 "desktop manifest not found at $MANIFEST_PATH"
[[ -f "$ICON_PATH" ]] || die 2 "macOS icon not found at $ICON_PATH"

HOST_OS="$(uname -s)"
if [[ "$NO_INSTALL" -eq 0 && "$HOST_OS" != "Darwin" ]]; then
  die 2 "installing to /Applications is only supported on macOS (pass --no-install to assemble the bundle locally)"
fi

VERSION="$(parse_package_version "$MANIFEST_PATH")"
[[ -n "$VERSION" ]] || die 1 "failed to parse [package] version from $MANIFEST_PATH"
VERSION_XML="$(xml_escape "$VERSION")"

build_web_ui() {
  command -v npm >/dev/null 2>&1 || die 2 "npm not found in PATH; install Node.js 22 to build the web UI"
  printf '==> Building the web UI (ui/dist)...\n' >&2
  (cd "$REPO_ROOT/ui" && npm ci && npm run build)
  [[ -f "$REPO_ROOT/ui/dist/index.html" ]] || die 1 "web UI build produced no ui/dist/index.html"
}

build_web_ui
printf '==> Building %s v%s (release)...\n' "$BINARY_NAME" "$VERSION" >&2
cargo build --manifest-path "$MANIFEST_PATH" --release

[[ -f "$BINARY_PATH" ]] || die 1 "expected release binary not found at $BINARY_PATH"

printf '==> Assembling %s...\n' "$APP_BUNDLE" >&2
rm -rf "$APP_BUNDLE"
mkdir -p "$APP_BUNDLE/Contents/MacOS" "$APP_BUNDLE/Contents/Resources"

cp "$BINARY_PATH" "$APP_BUNDLE/Contents/MacOS/$BINARY_NAME"
chmod 755 "$APP_BUNDLE/Contents/MacOS/$BINARY_NAME"

cp "$ICON_PATH" "$APP_BUNDLE/Contents/Resources/icon.icns"

PLIST_PATH="$APP_BUNDLE/Contents/Info.plist"
cat >"$PLIST_PATH" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key>
  <string>Swarm Runner</string>
  <key>CFBundleDisplayName</key>
  <string>Swarm Runner</string>
  <key>CFBundleIdentifier</key>
  <string>com.swarmrunner.desktop</string>
  <key>CFBundleExecutable</key>
  <string>swarm-runner-desktop</string>
  <key>CFBundleIconFile</key>
  <string>icon.icns</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>${VERSION_XML}</string>
  <key>CFBundleVersion</key>
  <string>${VERSION_XML}</string>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>LSMinimumSystemVersion</key>
  <string>11.0</string>
</dict>
</plist>
EOF

if [[ "$HOST_OS" == "Darwin" ]]; then
  command -v plutil >/dev/null 2>&1 || die 2 "plutil not found in PATH"
  command -v codesign >/dev/null 2>&1 || die 2 "codesign not found in PATH"

  printf '==> Validating Info.plist with plutil...\n' >&2
  plutil -lint "$PLIST_PATH" >&2

  SIGN_IDENTITY="$(detect_signing_identity)"
  if [[ -n "$SIGN_IDENTITY" ]]; then
    printf '==> Signing %s with identity %s...\n' "$APP_BUNDLE" "$SIGN_IDENTITY" >&2
    codesign --force --deep --timestamp=none --sign "$SIGN_IDENTITY" "$APP_BUNDLE" >&2
  else
    printf '==> Ad-hoc signing %s...\n' "$APP_BUNDLE" >&2
    codesign --force --deep --sign - "$APP_BUNDLE" >&2
  fi
fi

if [[ "$NO_INSTALL" -eq 1 ]]; then
  printf '%s\n' "$APP_BUNDLE"
  exit 0
fi

printf '==> Installing to %s...\n' "$INSTALL_DEST" >&2
rm -rf "$INSTALL_DEST"
if command -v ditto >/dev/null 2>&1; then
  ditto "$APP_BUNDLE" "$INSTALL_DEST"
else
  cp -R "$APP_BUNDLE" "$INSTALL_DEST"
fi
# macOS lists every app bundle it finds, so the build copy would show up as a second Swarm Runner.
rm -rf "$APP_BUNDLE"

LAUNCH_AGENT_PLIST="${HOME:-}/Library/LaunchAgents/com.swarmrunner.hub.plist"
LEGACY_LAUNCH_AGENT_PLIST="${HOME:-}/Library/LaunchAgents/dev.swarm-runner.hub.plist"
INSTALLED_BIN="$INSTALL_DEST/Contents/MacOS/$BINARY_NAME"
MIGRATED_LEGACY=0
if [[ "$NO_SERVICE_REFRESH" -eq 0 && -n "${HOME:-}" && -f "$LEGACY_LAUNCH_AGENT_PLIST" ]]; then
  printf '==> Unloading the legacy launchd daemon (%s)...\n' "$LEGACY_LAUNCH_AGENT_PLIST" >&2
  launchctl bootout "gui/$(id -u)" "$LEGACY_LAUNCH_AGENT_PLIST" >/dev/null 2>&1 || true
  rm -f "$LEGACY_LAUNCH_AGENT_PLIST"
  MIGRATED_LEGACY=1
fi
if [[ "$NO_SERVICE_REFRESH" -eq 0 && -n "${HOME:-}" && ( -f "$LAUNCH_AGENT_PLIST" || "$MIGRATED_LEGACY" -eq 1 ) ]]; then
  printf '==> Refreshing existing launchd daemon (%s)...\n' "$LAUNCH_AGENT_PLIST" >&2
  if ! "$INSTALLED_BIN" service install >&2; then
    "$INSTALLED_BIN" service restart >&2 || printf 'warning: could not refresh launchd daemon; continuing.\n' >&2
  fi
fi

printf 'Installed /Applications/Swarm Runner.app — open via Spotlight or Applications!\n'
