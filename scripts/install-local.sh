#!/usr/bin/env bash
set -euo pipefail

# Build/install swarm-runner CLI locally, sign it on macOS with a stable
# Developer ID / Apple Development identity so macOS TCC permissions survive
# rebuilds, optionally rebuild Swarm Runner.app, and restart the launchd Hub.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd -P)"

CLI_IDENTIFIER="dev.swarm-runner.cli"
SKIP_BUILD=0
WITH_APP=0
NO_RESTART=0
TMP_BIN=""

cleanup() {
  if [[ -n "${TMP_BIN:-}" ]]; then
    rm -f "$TMP_BIN" "${TMP_BIN}.cstemp"
  fi
}
trap cleanup EXIT INT TERM

usage() {
  cat <<'EOF'
Usage: scripts/install-local.sh [OPTIONS]

Build and install the local `swarm-runner` CLI binary (`cargo install --path . --force`),
sign it on macOS with an auto-detected Apple signing identity and stable identifier
(`dev.swarm-runner.cli`) so macOS TCC grants survive rebuilds, optionally update
/Applications/Swarm Runner.app, and restart the launchd Hub service if installed.

Options:
  --skip-build          Skip `cargo install --path . --force`; sign the already-installed
                        binary and run any post-install steps.
  --with-app            Also build and install /Applications/Swarm Runner.app via
                        scripts/install-app.sh --no-service-refresh.
  --no-restart          Do not restart the launchd Hub daemon after installing.
  -h, --help            Show this help message and exit 0.

Environment variables:
  APPLE_SIGNING_IDENTITY  Signing identity passed to `codesign --sign`. By default on
                          macOS, auto-detects the first valid "Developer ID Application"
                          or fallback "Apple Development" identity from the keychain.
                          Set to `-` to skip signing and keep the linker ad-hoc signature.
EOF
}

die() {
  local code="$1"
  shift
  printf 'error: %s\n' "$*" >&2
  exit "$code"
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

resolve_installed_bin() {
  if [[ -n "${CARGO_INSTALL_ROOT:-}" ]]; then
    printf '%s/bin/swarm-runner\n' "${CARGO_INSTALL_ROOT%/}"
  elif [[ -n "${CARGO_HOME:-}" ]]; then
    printf '%s/bin/swarm-runner\n' "${CARGO_HOME%/}"
  elif [[ -n "${HOME:-}" ]]; then
    printf '%s/.cargo/bin/swarm-runner\n' "${HOME%/}"
  else
    die 2 "cannot resolve installed binary path (CARGO_INSTALL_ROOT, CARGO_HOME, and HOME are all unset)"
  fi
}

while (($# > 0)); do
  case "$1" in
    --skip-build)
      SKIP_BUILD=1
      shift
      ;;
    --with-app)
      WITH_APP=1
      shift
      ;;
    --no-restart)
      NO_RESTART=1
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

INSTALLED_BIN="$(resolve_installed_bin)"

if [[ "$SKIP_BUILD" -eq 0 ]]; then
  command -v cargo >/dev/null 2>&1 || die 2 "cargo not found in PATH; install Rust from https://rustup.rs"
  printf '==> Installing swarm-runner CLI from %s...\n' "$REPO_ROOT" >&2
  cargo install --path "$REPO_ROOT" --force
fi

[[ -f "$INSTALLED_BIN" ]] || die 1 "expected installed CLI binary not found at $INSTALLED_BIN"

if [[ "$(uname -s)" == "Darwin" ]]; then
  command -v codesign >/dev/null 2>&1 || die 2 "codesign not found in PATH"
  SIGN_IDENTITY="$(detect_signing_identity)"
  if [[ -n "$SIGN_IDENTITY" ]]; then
    printf '==> Signing %s with identity %s (identifier %s)...\n' "$INSTALLED_BIN" "$SIGN_IDENTITY" "$CLI_IDENTIFIER" >&2
    TMP_BIN="$(mktemp "${INSTALLED_BIN}.codesign.XXXXXX")"
    cp -p "$INSTALLED_BIN" "$TMP_BIN"
    codesign --force --timestamp=none --sign "$SIGN_IDENTITY" --identifier "$CLI_IDENTIFIER" "$TMP_BIN" >&2
    mv -f "$TMP_BIN" "$INSTALLED_BIN"
    TMP_BIN=""
  else
    printf '==> No Apple signing identity selected; leaving %s ad-hoc signed.\n' "$INSTALLED_BIN" >&2
  fi
fi

if [[ "$WITH_APP" -eq 1 ]]; then
  "$SCRIPT_DIR/install-app.sh" --no-service-refresh
fi

LAUNCH_AGENT_PLIST="${HOME:-}/Library/LaunchAgents/dev.swarm-runner.hub.plist"
if [[ "$NO_RESTART" -eq 0 && "$(uname -s)" == "Darwin" && -n "${HOME:-}" && -f "$LAUNCH_AGENT_PLIST" ]]; then
  printf '==> Restarting launchd daemon (%s)...\n' "$LAUNCH_AGENT_PLIST" >&2
  "$INSTALLED_BIN" service restart >&2 || printf 'warning: could not restart launchd daemon; continuing.\n' >&2
fi

printf 'Installed %s\n' "$INSTALLED_BIN"
