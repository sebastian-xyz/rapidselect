#!/usr/bin/env bash
# Builds RapidSelect macOS release artifacts (.dmg and signed/portable .app.zip)
# for Apple Silicon, Intel, or Universal binaries, with optional Apple code signing
# and notarization via environment variables.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=scripts/release-common.sh
source "${SCRIPT_DIR}/release-common.sh"

ARCH="universal"
BUNDLES="app,dmg"
OUT_DIR=""
SKIP_CHECKS=0
STRICT_AUDIT=0
INSTALL_TARGETS=0
REQUIRE_SIGNED=0
MAKE_ZIP=1

usage() {
  cat <<'EOF'
Usage: scripts/build-release-macos.sh [options]

Options:
  --arch <mode>      Target architecture: universal (default) | arm64 | x64
  --bundles <list>   Comma-separated Tauri bundles (default: app,dmg)
  --out <dir>        Custom output directory (default: release-artifacts/v<ver>/macos)
  --install-targets  Automatically run `rustup target add` for missing macOS targets
  --require-signed   Abort unless APPLE_SIGNING_IDENTITY is configured
  --no-zip           Skip building the notarization-friendly .app.zip archive
  --skip-checks      Skip unit tests, clippy, and dependency audit before building
  --strict-audit     Fail release build if scripts/audit-deps.sh reports advisories
  -h, --help         Show this help

Optional Code Signing & Notarization Environment Variables (native Tauri v2):
  APPLE_SIGNING_IDENTITY   Developer ID Application certificate identity
  APPLE_API_KEY            App Store Connect API Key ID (recommended for notarization)
  APPLE_API_ISSUER         App Store Connect Issuer UUID
  APPLE_API_KEY_PATH       Path to AuthKey_<ID>.p8 private key
  -- or Apple ID mode --
  APPLE_ID                 Apple ID email
  APPLE_PASSWORD           App-specific password
  APPLE_TEAM_ID            10-character Apple Developer Team ID
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --arch)
      [ "$#" -ge 2 ] || rs_die "--arch requires a value (universal | arm64 | x64)."
      ARCH="$2"
      shift 2
      ;;
    --bundles)
      [ "$#" -ge 2 ] || rs_die "--bundles requires a value."
      BUNDLES="$2"
      shift 2
      ;;
    --out)
      [ "$#" -ge 2 ] || rs_die "--out requires a value."
      OUT_DIR="$2"
      shift 2
      ;;
    --install-targets)
      INSTALL_TARGETS=1
      shift
      ;;
    --require-signed)
      REQUIRE_SIGNED=1
      shift
      ;;
    --no-zip)
      MAKE_ZIP=0
      shift
      ;;
    --skip-checks)
      SKIP_CHECKS=1
      shift
      ;;
    --strict-audit)
      STRICT_AUDIT=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      rs_die "Unknown option: $1 (see --help)"
      ;;
  esac
done

if [ "$(uname -s)" != "Darwin" ]; then
  rs_die "This script must be run on macOS (detected: $(uname -s))."
fi

case "$ARCH" in
  universal)
    TAURI_TARGET="universal-apple-darwin"
    REQUIRED_RUST_TARGETS=(aarch64-apple-darwin x86_64-apple-darwin)
    ;;
  arm64|aarch64)
    ARCH="arm64"
    TAURI_TARGET="aarch64-apple-darwin"
    REQUIRED_RUST_TARGETS=(aarch64-apple-darwin)
    ;;
  x64|x86_64)
    ARCH="x64"
    TAURI_TARGET="x86_64-apple-darwin"
    REQUIRED_RUST_TARGETS=(x86_64-apple-darwin)
    ;;
  *)
    rs_die "Unsupported --arch '${ARCH}'. Use: universal, arm64, or x64."
    ;;
esac

cd "$RS_ROOT_DIR"

rs_require_cmd node "Install Node.js 20+ (e.g. brew install node)."
rs_require_cmd npm "Install npm."
rs_require_cmd cargo "Install Rust via rustup."
rs_require_cmd rustup "Install rustup."
rs_require_cmd xcode-select "Install Xcode Command Line Tools (xcode-select --install)."

if ! xcode-select -p >/dev/null 2>&1; then
  rs_die "Xcode Command Line Tools are not installed. Run: xcode-select --install"
fi

# Verify / install required Rust targets
installed_targets="$(rustup target list --installed)"
missing_targets=()
for t in "${REQUIRED_RUST_TARGETS[@]}"; do
  if ! printf '%s\n' "$installed_targets" | grep -qx "$t"; then
    missing_targets+=("$t")
  fi
done
if [ "${#missing_targets[@]}" -gt 0 ]; then
  if [ "$INSTALL_TARGETS" -eq 1 ]; then
    rs_log "Installing missing Rust targets: ${missing_targets[*]}..."
    rustup target add "${missing_targets[@]}"
  else
    rs_die "Missing Rust target(s): ${missing_targets[*]}.
  Install with: rustup target add ${missing_targets[*]}
  Or re-run with: --install-targets"
  fi
fi

# Validate signing / notarization configuration before compiling
HAS_SIGNING=0
if [ -n "${APPLE_SIGNING_IDENTITY:-}" ]; then
  HAS_SIGNING=1
  rs_log "Code signing enabled (APPLE_SIGNING_IDENTITY set)."
elif [ "$REQUIRE_SIGNED" -eq 1 ]; then
  rs_die "--require-signed was specified, but APPLE_SIGNING_IDENTITY is not set."
else
  rs_warn "APPLE_SIGNING_IDENTITY is not set -> building unsigned / ad-hoc local macOS release."
fi

# Catch incomplete notarization env vars early
if [ -n "${APPLE_API_KEY:-}${APPLE_API_ISSUER:-}${APPLE_API_KEY_PATH:-}" ]; then
  if [ -z "${APPLE_API_KEY:-}" ] || [ -z "${APPLE_API_ISSUER:-}" ] || [ -z "${APPLE_API_KEY_PATH:-}" ]; then
    rs_die "Incomplete App Store Connect API notarization config: set APPLE_API_KEY, APPLE_API_ISSUER, and APPLE_API_KEY_PATH."
  fi
  [ -f "$APPLE_API_KEY_PATH" ] || rs_die "APPLE_API_KEY_PATH does not exist: ${APPLE_API_KEY_PATH}"
  [ "$HAS_SIGNING" -eq 1 ] || rs_die "Notarization requires APPLE_SIGNING_IDENTITY to be set."
elif [ -n "${APPLE_ID:-}${APPLE_PASSWORD:-}${APPLE_TEAM_ID:-}" ]; then
  if [ -z "${APPLE_ID:-}" ] || [ -z "${APPLE_PASSWORD:-}" ] || [ -z "${APPLE_TEAM_ID:-}" ]; then
    rs_die "Incomplete Apple ID notarization config: set APPLE_ID, APPLE_PASSWORD, and APPLE_TEAM_ID."
  fi
  [ "$HAS_SIGNING" -eq 1 ] || rs_die "Notarization requires APPLE_SIGNING_IDENTITY to be set."
fi

VERSION="$(rs_read_and_verify_version)"
OUT_DIR="${OUT_DIR:-${RS_ROOT_DIR}/release-artifacts/v${VERSION}/macos}"
export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-11.0}"

rs_log "Building RapidSelect v${VERSION} for macOS (${ARCH} -> ${TAURI_TARGET}, min macOS ${MACOSX_DEPLOYMENT_TARGET})"

rs_ensure_node_modules

if [ "$SKIP_CHECKS" -eq 0 ]; then
  rs_run_prebuild_checks "$STRICT_AUDIT"
else
  rs_warn "Skipping tests, clippy, and dependency audit (--skip-checks)."
fi

rs_log "Running Tauri macOS release build..."
"${RS_ROOT_DIR}/node_modules/.bin/tauri" build --target "$TAURI_TARGET" --bundles "$BUNDLES" -- --locked

BUNDLE_DIR="${RS_ROOT_DIR}/src-tauri/target/${TAURI_TARGET}/release/bundle"
mkdir -p "$OUT_DIR"
rm -f "${OUT_DIR}"/*.dmg "${OUT_DIR}"/*.zip

if [ -d "${BUNDLE_DIR}/dmg" ]; then
  while IFS= read -r -d '' dmg; do
    cp -f "$dmg" "$OUT_DIR/"
  done < <(find "${BUNDLE_DIR}/dmg" -maxdepth 1 -type f -name "*.dmg" -print0)
fi

if [ "$MAKE_ZIP" -eq 1 ] && [ -d "${BUNDLE_DIR}/macos/RapidSelect.app" ]; then
  ZIP_NAME="RapidSelect_${VERSION}_macos_${ARCH}.app.zip"
  rs_log "Packaging ${ZIP_NAME} via ditto (preserving signatures & symlinks)..."
  ditto -c -k --sequesterRsrc --keepParent "${BUNDLE_DIR}/macos/RapidSelect.app" "${OUT_DIR}/${ZIP_NAME}"
fi

rs_write_checksums "$OUT_DIR" "SHA256SUMS-macos-${ARCH}.txt"

rs_log "macOS release artifacts ready in ${OUT_DIR}:"
ls -lh "$OUT_DIR"
if [ "$HAS_SIGNING" -eq 0 ]; then
  rs_warn "Unsigned build: on another Mac, remove quarantine with: xattr -dr com.apple.quarantine /Applications/RapidSelect.app"
fi
