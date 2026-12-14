#!/usr/bin/env bash
# Builds RapidSelect macOS release artifacts (.dmg and signed/portable .app.zip)
# for Apple Silicon, Intel, or Universal binaries, with strict Apple code signing
# and notarization validation and manifest-only SHA-256 checksums.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=scripts/release-common.sh
source "${SCRIPT_DIR}/release-common.sh"

rs_macos_usage() {
  cat <<'EOF'
Usage: scripts/build-release-macos.sh [options]

Options:
  --arch <mode>           Target architecture: universal (default) | arm64 | x64
  --bundles <list>        Comma-separated Tauri bundles (default: app,dmg; also supports all, none)
  --out <dir>             Custom output directory (default: release-artifacts/v<ver>/macos/<arch>)
  --install-targets       Automatically run `rustup target add` for missing macOS targets
  --require-signed        Require Developer ID Application signing, complete notarization credentials,
                          and post-build codesign, Gatekeeper (spctl), and stapler verification
  --verify-signing-only   Validate signing/notarization env vars and verify an existing .app (and optional .dmg)
                          Usage: --verify-signing-only <app_path> [--dmg <dmg_path>]
  --no-zip                Skip building the notarization-friendly .app.zip archive
  --skip-checks           Skip unit tests, clippy, and dependency audit before building
  --strict-audit          Fail release build if scripts/audit-deps.sh fails (default)
  --allow-audit-warnings  Continue if scripts/audit-deps.sh fails (local development only)
  -h, --help              Show this help

Code Signing & Notarization Environment Variables (native Tauri v2):
  APPLE_SIGNING_IDENTITY   Developer ID Application certificate identity (or 40-char SHA-1 hash)
  APPLE_API_KEY            App Store Connect API Key ID (recommended for notarization)
  APPLE_API_ISSUER         App Store Connect Issuer UUID
  APPLE_API_KEY_PATH       Path to AuthKey_<ID>.p8 private key
  -- or Apple ID mode --
  APPLE_ID                 Apple ID email
  APPLE_PASSWORD           App-specific password
  APPLE_TEAM_ID            10-character Apple Developer Team ID
EOF
}

rs_macos_trim() {
  local val="$1"
  val="${val#"${val%%[![:space:]]*}"}"
  val="${val%"${val##*[![:space:]]}"}"
  printf '%s' "$val"
}

# Validates APPLE_SIGNING_IDENTITY and notarization credentials.
# Sets global HAS_SIGNING (0|1) and HAS_NOTARIZATION (0|1).
rs_macos_validate_signing_config() {
  local require_signed="${1:-0}"
  HAS_SIGNING=0
  HAS_NOTARIZATION=0

  local raw_identity="${APPLE_SIGNING_IDENTITY-}"
  local trimmed_identity
  trimmed_identity="$(rs_macos_trim "$raw_identity")"

  if [ -n "${APPLE_SIGNING_IDENTITY+x}" ] && [ -z "$trimmed_identity" ]; then
    if [ -n "$raw_identity" ] || [ "$require_signed" -eq 1 ]; then
      rs_die "APPLE_SIGNING_IDENTITY must not be empty or whitespace-only."
    fi
  fi

  if [ -n "$trimmed_identity" ]; then
    if [ "$trimmed_identity" = "-" ]; then
      rs_die "Ad-hoc signing identity ('-') is not permitted for macOS releases."
    fi

    local is_dev_id=0
    if [[ "$trimmed_identity" == "Developer ID Application:"* ]] && [ -n "$(rs_macos_trim "${trimmed_identity#Developer ID Application:}")" ]; then
      is_dev_id=1
    elif [[ "$trimmed_identity" =~ ^[0-9A-Fa-f]{40}$ ]]; then
      is_dev_id=1
    fi

    if [ "$require_signed" -eq 1 ] && [ "$is_dev_id" -ne 1 ]; then
      rs_die "--require-signed requires APPLE_SIGNING_IDENTITY to be a 'Developer ID Application: ...' identity or 40-character SHA-1 hash (got: '${trimmed_identity}')."
    fi

    HAS_SIGNING=1
    rs_log "Code signing enabled (APPLE_SIGNING_IDENTITY validated)."
  elif [ "$require_signed" -eq 1 ]; then
    rs_die "--require-signed was specified, but APPLE_SIGNING_IDENTITY is not set."
  else
    rs_warn "APPLE_SIGNING_IDENTITY is not set -> building unsigned local development macOS artifact."
  fi

  local api_key api_issuer api_key_path apple_id apple_password apple_team_id
  api_key="$(rs_macos_trim "${APPLE_API_KEY:-}")"
  api_issuer="$(rs_macos_trim "${APPLE_API_ISSUER:-}")"
  api_key_path="$(rs_macos_trim "${APPLE_API_KEY_PATH:-}")"
  apple_id="$(rs_macos_trim "${APPLE_ID:-}")"
  apple_password="$(rs_macos_trim "${APPLE_PASSWORD:-}")"
  apple_team_id="$(rs_macos_trim "${APPLE_TEAM_ID:-}")"

  local has_api_any=0
  local has_id_any=0
  [ -n "${api_key}${api_issuer}${api_key_path}" ] && has_api_any=1
  [ -n "${apple_id}${apple_password}${apple_team_id}" ] && has_id_any=1

  if [ "$has_api_any" -eq 1 ]; then
    if [ -z "$api_key" ] || [ -z "$api_issuer" ] || [ -z "$api_key_path" ]; then
      rs_die "Incomplete App Store Connect API notarization config: set APPLE_API_KEY, APPLE_API_ISSUER, and APPLE_API_KEY_PATH."
    fi
    [ -f "$api_key_path" ] || rs_die "APPLE_API_KEY_PATH does not exist: ${api_key_path}"
    [ "$HAS_SIGNING" -eq 1 ] || rs_die "Notarization requires APPLE_SIGNING_IDENTITY to be set."
    HAS_NOTARIZATION=1
  elif [ "$has_id_any" -eq 1 ]; then
    if [ -z "$apple_id" ] || [ -z "$apple_password" ] || [ -z "$apple_team_id" ]; then
      rs_die "Incomplete Apple ID notarization config: set APPLE_ID, APPLE_PASSWORD, and APPLE_TEAM_ID."
    fi
    [ "$HAS_SIGNING" -eq 1 ] || rs_die "Notarization requires APPLE_SIGNING_IDENTITY to be set."
    HAS_NOTARIZATION=1
  elif [ "$require_signed" -eq 1 ]; then
    rs_die "--require-signed requires complete notarization credentials (APPLE_API_KEY + APPLE_API_ISSUER + APPLE_API_KEY_PATH, or APPLE_ID + APPLE_PASSWORD + APPLE_TEAM_ID)."
  fi
}

# Verifies built macOS artifacts with codesign, Gatekeeper (spctl), and xcrun stapler.
rs_macos_verify_signed_artifacts() {
  local require_signed="$1"
  local has_signing="$2"
  local has_notarization="$3"
  local app_path="$4"
  shift 4

  if [ "$require_signed" -ne 1 ] && [ "$has_signing" -ne 1 ]; then
    return 0
  fi

  [ -d "$app_path" ] || rs_die "Expected signed macOS app bundle not found at: ${app_path}"

  rs_require_cmd codesign "Install Xcode Command Line Tools."
  rs_log "Verifying code signature on ${app_path}..."
  codesign --verify --deep --strict --verbose=2 "$app_path" \
    || rs_die "codesign strict verification failed for ${app_path}."

  local cs_info
  cs_info="$(codesign -dvv "$app_path" 2>&1)" \
    || rs_die "codesign -dvv failed for ${app_path}."

  if printf '%s\n' "$cs_info" | grep -q 'Signature=adhoc'; then
    rs_die "Ad-hoc signature detected on ${app_path}; Developer ID signing is required."
  fi

  if [ "$require_signed" -eq 1 ]; then
    if ! printf '%s\n' "$cs_info" | grep -q 'Authority=Developer ID Application:'; then
      rs_die "Expected 'Authority=Developer ID Application:' in codesign output for ${app_path}."
    fi

    rs_require_cmd spctl "Install macOS security assessment tools (spctl)."
    rs_log "Verifying Gatekeeper assessment (spctl) on ${app_path}..."
    spctl -a -t exec -vv "$app_path" \
      || rs_die "Gatekeeper assessment (spctl) failed for ${app_path}."
  fi

  if [ "$require_signed" -eq 1 ] || [ "$has_notarization" -eq 1 ]; then
    rs_require_cmd xcrun "Install Xcode Command Line Tools."
    rs_log "Validating stapled notarization ticket on ${app_path}..."
    xcrun stapler validate "$app_path" \
      || rs_die "Notarization stapler validation failed for ${app_path}."

    local dmg_path
    for dmg_path in "$@"; do
      [ -f "$dmg_path" ] || rs_die "Expected .dmg artifact not found for stapler validation: ${dmg_path}"
      rs_log "Validating stapled notarization ticket on ${dmg_path}..."
      xcrun stapler validate "$dmg_path" \
        || rs_die "Notarization stapler validation failed for ${dmg_path}."
    done
  fi
}

rs_macos_main() {
  local ARCH="universal"
  local BUNDLES="app,dmg"
  local OUT_DIR=""
  local SKIP_CHECKS=0
  local STRICT_AUDIT=1
  local INSTALL_TARGETS=0
  local REQUIRE_SIGNED=0
  local MAKE_ZIP=1
  local VERIFY_SIGNING_ONLY=0
  local VERIFY_APP_PATH=""
  local VERIFY_DMG_PATHS=()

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
      --verify-signing-only)
        [ "$#" -ge 2 ] || rs_die "--verify-signing-only requires a path to a .app bundle."
        VERIFY_SIGNING_ONLY=1
        VERIFY_APP_PATH="$2"
        shift 2
        ;;
      --dmg)
        [ "$#" -ge 2 ] || rs_die "--dmg requires a path to a .dmg file."
        VERIFY_DMG_PATHS+=("$2")
        shift 2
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
      --allow-audit-warnings)
        STRICT_AUDIT=0
        shift
        ;;
      -h|--help)
        rs_macos_usage
        exit 0
        ;;
      *)
        rs_die "Unknown option: $1 (see --help)"
        ;;
    esac
  done

  if [ "$VERIFY_SIGNING_ONLY" -eq 1 ]; then
    rs_macos_validate_signing_config "$REQUIRE_SIGNED"
    rs_macos_verify_signed_artifacts \
      "$REQUIRE_SIGNED" \
      "$HAS_SIGNING" \
      "$HAS_NOTARIZATION" \
      "$VERIFY_APP_PATH" \
      "${VERIFY_DMG_PATHS[@]+"${VERIFY_DMG_PATHS[@]}"}"
    rs_log "macOS signing and notarization verification passed."
    return 0
  fi

  if [ "$(uname -s)" != "Darwin" ]; then
    rs_die "This script must be run on macOS (detected: $(uname -s))."
  fi

  local TAURI_TARGET
  local REQUIRED_RUST_TARGETS=()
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

  rs_require_cmd node "Install Node.js 22.12+ (or 24+, e.g. brew install node)."
  rs_require_cmd npm "Install npm 10.9+."
  rs_require_cmd cargo "Install Rust 1.92+ via rustup."
  rs_require_cmd rustc "Install Rust 1.92+ via rustup."
  rs_require_cmd rustup "Install rustup."
  rs_require_cmd xcode-select "Install Xcode Command Line Tools (xcode-select --install)."
  rs_verify_toolchains

  if ! xcode-select -p >/dev/null 2>&1; then
    rs_die "Xcode Command Line Tools are not installed. Run: xcode-select --install"
  fi

  local PARSED_BUNDLES NORMALIZED_BUNDLES_CSV
  PARSED_BUNDLES="$(rs_parse_bundles "$BUNDLES" "app,dmg")"
  if [ -z "$PARSED_BUNDLES" ]; then
    rs_die "No macOS bundles selected (--bundles none produces no distributable macOS artifacts)."
  fi
  if ! rs_bundle_enabled "dmg" "$PARSED_BUNDLES" && [ "$MAKE_ZIP" -eq 0 ]; then
    rs_die "Nothing to package: --bundles '${BUNDLES}' excludes dmg and --no-zip disables .app.zip."
  fi
  NORMALIZED_BUNDLES_CSV="$(printf '%s\n' "$PARSED_BUNDLES" | paste -sd, -)"

  # Verify / install required Rust targets
  local installed_targets t
  installed_targets="$(rustup target list --installed)"
  local missing_targets=()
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
  rs_macos_validate_signing_config "$REQUIRE_SIGNED"

  local VERSION
  VERSION="$(rs_read_and_verify_version)"
  OUT_DIR="${OUT_DIR:-${RS_ROOT_DIR}/release-artifacts/v${VERSION}/macos/${ARCH}}"
  export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-11.0}"

  rs_log "Building RapidSelect v${VERSION} for macOS (${ARCH} -> ${TAURI_TARGET}, bundles: ${NORMALIZED_BUNDLES_CSV}, min macOS ${MACOSX_DEPLOYMENT_TARGET})"

  rs_ensure_node_modules

  if [ "$SKIP_CHECKS" -eq 0 ]; then
    rs_run_prebuild_checks "$STRICT_AUDIT"
  else
    rs_warn "Skipping tests, clippy, and dependency audit (--skip-checks)."
  fi

  local BUNDLE_DIR="${RS_ROOT_DIR}/src-tauri/target/${TAURI_TARGET}/release/bundle"

  # Clean prior Tauri bundle outputs so stale older versions can never be copied into this release.
  rs_log "Cleaning previous Tauri bundle outputs in ${BUNDLE_DIR}..."
  rm -rf "${BUNDLE_DIR}/dmg" "${BUNDLE_DIR}/macos"

  rs_log "Running Tauri macOS release build..."
  "${RS_ROOT_DIR}/node_modules/.bin/tauri" build --target "$TAURI_TARGET" --bundles "$NORMALIZED_BUNDLES_CSV" -- --locked

  mkdir -p "$(dirname "$OUT_DIR")"
  ARTIFACT_STAGE_DIR="$(mktemp -d "$(dirname "$OUT_DIR")/.rapidselect-stage.XXXXXX")"
  trap 'if [ -n "${ARTIFACT_STAGE_DIR:-}" ]; then rm -rf "$ARTIFACT_STAGE_DIR"; fi' EXIT

  local ARTIFACT_MANIFEST=()
  local BUILT_DMGS=()
  local dmg base

  if rs_bundle_enabled "dmg" "$PARSED_BUNDLES" && [ -d "${BUNDLE_DIR}/dmg" ]; then
    while IFS= read -r -d '' dmg; do
      base="$(basename "$dmg")"
      cp -f "$dmg" "${ARTIFACT_STAGE_DIR}/${base}"
      ARTIFACT_MANIFEST+=("$base")
      BUILT_DMGS+=("${ARTIFACT_STAGE_DIR}/${base}")
    done < <(find "${BUNDLE_DIR}/dmg" -maxdepth 1 -type f -name "*.dmg" -print0)
  fi

  local APP_PATH="${BUNDLE_DIR}/macos/RapidSelect.app"
  if [ "$REQUIRE_SIGNED" -eq 1 ] || [ "$HAS_SIGNING" -eq 1 ]; then
    rs_macos_verify_signed_artifacts \
      "$REQUIRE_SIGNED" \
      "$HAS_SIGNING" \
      "$HAS_NOTARIZATION" \
      "$APP_PATH" \
      "${BUILT_DMGS[@]+"${BUILT_DMGS[@]}"}"
  fi

  if [ "$MAKE_ZIP" -eq 1 ] && [ -d "$APP_PATH" ] && { rs_bundle_enabled "app" "$PARSED_BUNDLES" || rs_bundle_enabled "dmg" "$PARSED_BUNDLES"; }; then
    local ZIP_NAME="RapidSelect_${VERSION}_macos_${ARCH}.app.zip"
    rs_log "Packaging ${ZIP_NAME} via ditto (preserving signatures & symlinks)..."
    ditto -c -k --sequesterRsrc --keepParent "$APP_PATH" "${ARTIFACT_STAGE_DIR}/${ZIP_NAME}"
    ARTIFACT_MANIFEST+=("$ZIP_NAME")
  fi

  if [ "${#ARTIFACT_MANIFEST[@]}" -eq 0 ]; then
    rs_die "No macOS release artifacts were produced."
  fi

  rs_write_checksums "$ARTIFACT_STAGE_DIR" "SHA256SUMS-macos-${ARCH}.txt" "${ARTIFACT_MANIFEST[@]}"
  rs_publish_staged_dir "$ARTIFACT_STAGE_DIR" "$OUT_DIR"
  ARTIFACT_STAGE_DIR=""

  rs_log "macOS release artifacts ready in ${OUT_DIR}:"
  ls -lh "$OUT_DIR"
  if [ "$HAS_SIGNING" -eq 0 ]; then
    rs_warn "Unsigned build: intended for local development only. Distributable macOS releases require Developer ID Application signing and Apple notarization (re-run with --require-signed)."
  fi
}

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
  rs_macos_main "$@"
fi
