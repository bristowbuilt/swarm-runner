#!/bin/sh
set -eu

# Reproducible macOS .dmg packager for Swarm Runner.app.
# Builds swarm-runner-desktop (release), assembles Swarm Runner.app, applies
# Developer ID signing + notarization when credentials are present (or clean
# ad-hoc signing for local/unsigned beta builds), creates a drag-and-drop DMG
# with an /Applications symlink, and emits SHA-256 checksums.

SCRIPT_DIR="$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)"
REPO_ROOT="$(CDPATH='' cd -- "$SCRIPT_DIR/.." && pwd -P)"

MANIFEST_PATH="$REPO_ROOT/desktop/Cargo.toml"
ICON_PATH="$REPO_ROOT/desktop/icons/icon.icns"
BINARY_NAME="swarm-runner-desktop"
APP_NAME="Swarm Runner.app"

ARCH=""
VERSION=""
OUTPUT_DIR="$REPO_ROOT/dist/release"
CUSTOM_BINARY=""
SKIP_BUILD=0
DRY_RUN=0
WORK_DIR=""

cleanup() {
  if [ -n "${WORK_DIR:-}" ] && [ -d "$WORK_DIR" ]; then
    rm -rf "$WORK_DIR"
  fi
}
trap cleanup EXIT INT TERM

usage() {
  cat <<'EOF'
Usage: scripts/release-macos.sh [OPTIONS]

Build and package Swarm Runner.app into a reproducible macOS .dmg with
SHA-256 checksums, optional Apple Developer ID signing & notarization,
and graceful ad-hoc signing fallback when signing credentials are absent.

Options:
  --arch <arch>         Target architecture: arm64 (aarch64-apple-darwin) or
                        x86_64 (x86_64-apple-darwin). Defaults to host arch.
  --version <ver>       Override package version (defaults to desktop/Cargo.toml).
  --output-dir <dir>    Directory for .dmg, .sha256, and SHA256SUMS.txt
                        (default: dist/release).
  --binary <path>       Use an existing swarm-runner-desktop binary (implies --skip-build).
  --skip-build          Skip `cargo build` and package an already-built binary.
  --dry-run             Validate inputs and print planned steps without running
                        cargo, codesign, hdiutil, or notarytool.
  -h, --help            Show this help message and exit 0.

Optional signing & notarization environment variables:
  APPLE_SIGNING_IDENTITY  Developer ID Application signing identity.
                          When unset, falls back to ad-hoc signing (`codesign --sign -`).
  APPLE_ID                Apple ID email for `xcrun notarytool submit --wait`.
  APPLE_TEAM_ID           Apple Developer Team ID for notarization.
  APPLE_APP_PASSWORD      App-specific password for notarization.

Exit codes:
  0  Success
  1  Build, bundle assembly, signing, notarization, or DMG creation failure
  2  Invalid arguments, unsupported host OS, or missing required tool/file
EOF
}

die() {
  code="$1"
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
  awk '
    /^\[package\][[:space:]]*$/ { in_pkg = 1; next }
    /^\[/ { if (in_pkg) exit }
    in_pkg && /^[[:space:]]*version[[:space:]]*=/ {
      sub(/^[^=]*=[[:space:]]*"/, "")
      sub(/".*$/, "")
      print
      exit
    }
  ' "$1"
}

compute_sha256_file() {
  target_file="$1"
  if command -v shasum >/dev/null 2>&1; then
    (
      cd -- "$(dirname -- "$target_file")"
      shasum -a 256 "$(basename -- "$target_file")"
    )
  elif command -v sha256sum >/dev/null 2>&1; then
    (
      cd -- "$(dirname -- "$target_file")"
      sha256sum "$(basename -- "$target_file")"
    )
  else
    die 2 "neither shasum nor sha256sum found in PATH"
  fi
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --arch)
      [ "$#" -ge 2 ] || die 2 "--arch requires a value"
      ARCH="$2"
      shift 2
      ;;
    --version)
      [ "$#" -ge 2 ] || die 2 "--version requires a value"
      VERSION="$2"
      shift 2
      ;;
    --output-dir)
      [ "$#" -ge 2 ] || die 2 "--output-dir requires a value"
      OUTPUT_DIR="$2"
      shift 2
      ;;
    --binary)
      [ "$#" -ge 2 ] || die 2 "--binary requires a value"
      CUSTOM_BINARY="$2"
      SKIP_BUILD=1
      shift 2
      ;;
    --skip-build)
      SKIP_BUILD=1
      shift
      ;;
    --dry-run)
      DRY_RUN=1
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

[ -f "$MANIFEST_PATH" ] || die 2 "desktop manifest not found at $MANIFEST_PATH"
[ -f "$ICON_PATH" ] || die 2 "macOS icon not found at $ICON_PATH"

HOST_OS="$(uname -s)"
HOST_ARCH_RAW="$(uname -m)"

if [ -z "$ARCH" ]; then
  ARCH="$HOST_ARCH_RAW"
fi

case "$ARCH" in
  arm64|aarch64|aarch64-apple-darwin)
    ARCH_LABEL="arm64"
    RUST_TARGET="aarch64-apple-darwin"
    ;;
  x86_64|amd64|x86_64-apple-darwin)
    ARCH_LABEL="x86_64"
    RUST_TARGET="x86_64-apple-darwin"
    ;;
  *)
    die 2 "unsupported --arch '$ARCH' (expected arm64 or x86_64)"
    ;;
esac

case "$HOST_ARCH_RAW" in
  arm64|aarch64) HOST_ARCH_LABEL="arm64" ;;
  x86_64|amd64) HOST_ARCH_LABEL="x86_64" ;;
  *) HOST_ARCH_LABEL="$HOST_ARCH_RAW" ;;
esac

if [ -z "$VERSION" ]; then
  VERSION="$(parse_package_version "$MANIFEST_PATH")"
fi
VERSION="${VERSION#v}"
VERSION="${VERSION#V}"
[ -n "$VERSION" ] || die 1 "failed to resolve package version from $MANIFEST_PATH"
VERSION_XML="$(xml_escape "$VERSION")"

USE_EXPLICIT_TARGET=0
if [ "$ARCH_LABEL" != "$HOST_ARCH_LABEL" ]; then
  USE_EXPLICIT_TARGET=1
fi

if [ -n "$CUSTOM_BINARY" ]; then
  BINARY_PATH="$CUSTOM_BINARY"
elif [ "$USE_EXPLICIT_TARGET" -eq 1 ]; then
  BINARY_PATH="$REPO_ROOT/desktop/target/$RUST_TARGET/release/$BINARY_NAME"
else
  BINARY_PATH="$REPO_ROOT/desktop/target/release/$BINARY_NAME"
fi

DMG_NAME="Swarm-Runner-${VERSION}-${ARCH_LABEL}.dmg"
DMG_PATH="$OUTPUT_DIR/$DMG_NAME"
SHA_PATH="${DMG_PATH}.sha256"
CHECKSUMS_PATH="$OUTPUT_DIR/SHA256SUMS.txt"

SIGN_MODE="ad-hoc"
NOTARIZE_MODE="disabled"
if [ -n "${APPLE_SIGNING_IDENTITY:-}" ]; then
  SIGN_MODE="developer-id"
  if [ -n "${APPLE_ID:-}" ] && [ -n "${APPLE_TEAM_ID:-}" ] && [ -n "${APPLE_APP_PASSWORD:-}" ]; then
    NOTARIZE_MODE="enabled"
  fi
fi

if [ "$DRY_RUN" -eq 1 ]; then
  printf 'dry-run: version=%s arch=%s target=%s\n' "$VERSION" "$ARCH_LABEL" "$RUST_TARGET"
  if [ "$SKIP_BUILD" -eq 1 ]; then
    printf 'dry-run: build=skipped binary=%s\n' "$BINARY_PATH"
  elif [ "$USE_EXPLICIT_TARGET" -eq 1 ]; then
    printf 'dry-run: build=cargo build --manifest-path %s --release --target %s\n' "$MANIFEST_PATH" "$RUST_TARGET"
  else
    printf 'dry-run: build=cargo build --manifest-path %s --release\n' "$MANIFEST_PATH"
  fi
  printf 'dry-run: bundle=%s (with /Applications symlink in DMG)\n' "$APP_NAME"
  if [ "$SIGN_MODE" = "developer-id" ]; then
    printf 'dry-run: signing=codesign --force --deep --options runtime --timestamp\n'
  else
    printf 'dry-run: signing=codesign --force --deep --sign - (ad-hoc beta fallback)\n'
  fi
  if [ "$NOTARIZE_MODE" = "enabled" ]; then
    printf 'dry-run: notarization=xcrun notarytool submit --wait + xcrun stapler staple\n'
  else
    printf 'dry-run: notarization=skipped\n'
  fi
  printf 'dry-run: dmg=%s\n' "$DMG_PATH"
  printf 'dry-run: sha256=%s\n' "$SHA_PATH"
  printf 'dry-run: checksums=%s\n' "$CHECKSUMS_PATH"
  exit 0
fi

[ "$HOST_OS" = "Darwin" ] || die 2 "macOS .dmg packaging requires macOS (Darwin); pass --dry-run on non-macOS hosts"
command -v plutil >/dev/null 2>&1 || die 2 "plutil not found in PATH"
command -v codesign >/dev/null 2>&1 || die 2 "codesign not found in PATH"
command -v hdiutil >/dev/null 2>&1 || die 2 "hdiutil not found in PATH"

if [ "$SKIP_BUILD" -eq 0 ]; then
  command -v cargo >/dev/null 2>&1 || die 2 "cargo not found in PATH; install Rust from https://rustup.rs"
  command -v npm >/dev/null 2>&1 || die 2 "npm not found in PATH; install Node.js 22 to build the web UI"
  printf '==> Building the web UI (ui/dist)...\n' >&2
  (cd "$REPO_ROOT/ui" && npm ci && npm run build)
  [ -f "$REPO_ROOT/ui/dist/index.html" ] || die 1 "web UI build produced no ui/dist/index.html"
  printf '==> Building %s v%s (%s)...\n' "$BINARY_NAME" "$VERSION" "$RUST_TARGET" >&2
  if [ "$USE_EXPLICIT_TARGET" -eq 1 ]; then
    cargo build --manifest-path "$MANIFEST_PATH" --release --target "$RUST_TARGET"
  else
    cargo build --manifest-path "$MANIFEST_PATH" --release
  fi
fi

[ -f "$BINARY_PATH" ] || die 1 "expected release binary not found at $BINARY_PATH"

WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/swarm-runner-dmg.XXXXXX")"
STAGING_DIR="$WORK_DIR/dmg-stage"
APP_BUNDLE="$STAGING_DIR/$APP_NAME"
PLIST_PATH="$APP_BUNDLE/Contents/Info.plist"

printf '==> Assembling %s...\n' "$APP_NAME" >&2
mkdir -p "$APP_BUNDLE/Contents/MacOS" "$APP_BUNDLE/Contents/Resources"
cp "$BINARY_PATH" "$APP_BUNDLE/Contents/MacOS/$BINARY_NAME"
chmod 755 "$APP_BUNDLE/Contents/MacOS/$BINARY_NAME"
cp "$ICON_PATH" "$APP_BUNDLE/Contents/Resources/icon.icns"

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

printf '==> Validating Info.plist with plutil...\n' >&2
plutil -lint "$PLIST_PATH" >&2

if [ "$SIGN_MODE" = "developer-id" ]; then
  printf '==> Signing %s with Developer ID (hardened runtime + timestamp)...\n' "$APP_NAME" >&2
  codesign --force --deep --options runtime --timestamp --sign "$APPLE_SIGNING_IDENTITY" "$APP_BUNDLE" >&2
  codesign --verify --deep --strict --verbose=2 "$APP_BUNDLE" >&2
else
  printf '==> APPLE_SIGNING_IDENTITY not set; ad-hoc signing %s (unsigned beta build)...\n' "$APP_NAME" >&2
  codesign --force --deep --sign - "$APP_BUNDLE" >&2
fi

# Add /Applications symlink inside the DMG for 1-step drag-and-drop install.
ln -s /Applications "$STAGING_DIR/Applications"

mkdir -p "$OUTPUT_DIR"
rm -f "$DMG_PATH" "$SHA_PATH"

printf '==> Creating %s via hdiutil...\n' "$DMG_PATH" >&2
hdiutil create \
  -volname "Swarm Runner ${VERSION}" \
  -srcfolder "$STAGING_DIR" \
  -ov \
  -format UDZO \
  "$DMG_PATH" >&2

if [ "$SIGN_MODE" = "developer-id" ]; then
  printf '==> Signing %s...\n' "$DMG_NAME" >&2
  codesign --force --timestamp --sign "$APPLE_SIGNING_IDENTITY" "$DMG_PATH" >&2
  if [ "$NOTARIZE_MODE" = "enabled" ]; then
    command -v xcrun >/dev/null 2>&1 || die 2 "xcrun not found in PATH for notarization"
    printf '==> Submitting %s for Apple notarization...\n' "$DMG_NAME" >&2
    xcrun notarytool submit "$DMG_PATH" \
      --apple-id "$APPLE_ID" \
      --team-id "$APPLE_TEAM_ID" \
      --password "$APPLE_APP_PASSWORD" \
      --wait >&2
    printf '==> Stapling notarization ticket to %s...\n' "$DMG_NAME" >&2
    xcrun stapler staple "$DMG_PATH" >&2
    xcrun stapler validate "$DMG_PATH" >&2
  else
    printf '==> Notarization credentials incomplete (APPLE_ID/APPLE_TEAM_ID/APPLE_APP_PASSWORD); skipping notarytool.\n' >&2
  fi
fi

printf '==> Generating SHA-256 checksums...\n' >&2
compute_sha256_file "$DMG_PATH" >"$SHA_PATH"

# Refresh SHA256SUMS.txt across all .dmg artifacts currently in OUTPUT_DIR.
: >"$CHECKSUMS_PATH"
for artifact in "$OUTPUT_DIR"/*.dmg; do
  if [ -f "$artifact" ]; then
    compute_sha256_file "$artifact" >>"$CHECKSUMS_PATH"
  fi
done

printf '%s\n' "$DMG_PATH"
