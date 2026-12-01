#!/usr/bin/env bash
# Shared helpers for RapidSelect release build scripts (Linux & macOS).

set -euo pipefail

RS_SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
RS_ROOT_DIR="$(cd "${RS_SCRIPT_DIR}/.." && pwd)"

rs_log() {
  printf '\033[1;36m==>\033[0m %s\n' "$*"
}

rs_warn() {
  printf '\033[1;33mWARN:\033[0m %s\n' "$*" >&2
}

rs_die() {
  printf '\033[1;31mERROR:\033[0m %s\n' "$*" >&2
  exit 1
}

rs_require_cmd() {
  local cmd="$1"
  local hint="${2:-}"
  if ! command -v "$cmd" >/dev/null 2>&1; then
    if [ -n "$hint" ]; then
      rs_die "Missing required command '$cmd'. $hint"
    else
      rs_die "Missing required command '$cmd'."
    fi
  fi
}

# Reads and cross-checks version across package.json, src-tauri/tauri.conf.json, and src-tauri/Cargo.toml.
rs_read_and_verify_version() {
  local pkg_ver tauri_ver cargo_ver

  pkg_ver="$(node -e 'console.log(require("./package.json").version)' )"
  tauri_ver="$(node -e 'console.log(require("./src-tauri/tauri.conf.json").version)' )"
  cargo_ver="$(awk -F'"' '/^version *= *"/ { print $2; exit }' "${RS_ROOT_DIR}/src-tauri/Cargo.toml")"

  if [ -z "$pkg_ver" ] || [ -z "$tauri_ver" ] || [ -z "$cargo_ver" ]; then
    rs_die "Could not parse version from package.json / tauri.conf.json / Cargo.toml."
  fi

  if [ "$pkg_ver" != "$tauri_ver" ] || [ "$pkg_ver" != "$cargo_ver" ]; then
    rs_die "Version mismatch detected: package.json=${pkg_ver}, tauri.conf.json=${tauri_ver}, Cargo.toml=${cargo_ver}."
  fi

  printf '%s' "$pkg_ver"
}

rs_run_prebuild_checks() {
  local strict_audit="${1:-0}"

  rs_log "Running frontend tests, typecheck, and Rust tests/clippy..."
  npm run test
  npm run typecheck
  cargo test --manifest-path "${RS_ROOT_DIR}/src-tauri/Cargo.toml" --locked
  cargo clippy --manifest-path "${RS_ROOT_DIR}/src-tauri/Cargo.toml" --locked --all-targets -- -D warnings

  rs_log "Running dependency security audit..."
  if ! bash "${RS_ROOT_DIR}/scripts/audit-deps.sh"; then
    if [ "$strict_audit" -eq 1 ]; then
      rs_die "Dependency audit failed (--strict-audit enabled)."
    else
      rs_warn "Dependency audit reported issues (continuing; pass --strict-audit to fail on advisories)."
    fi
  fi
}

rs_ensure_node_modules() {
  if [ ! -d "${RS_ROOT_DIR}/node_modules" ]; then
    rs_log "Installing frontend dependencies with npm ci..."
    npm ci
  fi
}

rs_write_checksums() {
  local out_dir="$1"
  local checksum_file="$2"

  rs_log "Generating SHA-256 checksums (${checksum_file})..."
  (
    cd "$out_dir"
    rm -f "$checksum_file"
    local files=()
    local f
    for f in *; do
      [ -f "$f" ] || continue
      [ "$f" = "$checksum_file" ] && continue
      files+=("$f")
    done
    if [ "${#files[@]}" -eq 0 ]; then
      rs_die "No release artifacts found in ${out_dir}."
    fi
    if command -v sha256sum >/dev/null 2>&1; then
      sha256sum "${files[@]}" > "$checksum_file"
    elif command -v shasum >/dev/null 2>&1; then
      shasum -a 256 "${files[@]}" > "$checksum_file"
    else
      rs_die "Neither sha256sum nor shasum is installed."
    fi
  )
}
