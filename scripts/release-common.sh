#!/usr/bin/env bash
# Shared helpers for RapidSelect release build scripts (Linux & macOS).

set -euo pipefail

RS_SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
RS_ROOT_DIR="${RS_ROOT_DIR:-$(cd "${RS_SCRIPT_DIR}/.." && pwd)}"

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

rs_sha256_file() {
  local target="$1"
  [ -f "$target" ] || rs_die "Cannot hash missing file: ${target}"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$target" | awk '{ print $1 }'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$target" | awk '{ print $1 }'
  else
    rs_die "Neither sha256sum nor shasum is installed."
  fi
}

# Returns 0 if semantic version $1 >= $2 (accepts X.Y or X.Y.Z).
rs_semver_ge() {
  local ver_a="$1"
  local ver_b="$2"
  local a1=0 a2=0 a3=0 b1=0 b2=0 b3=0

  IFS='.' read -r a1 a2 a3 <<< "$ver_a"
  IFS='.' read -r b1 b2 b3 <<< "$ver_b"
  a2="${a2:-0}"
  a3="${a3:-0}"
  b2="${b2:-0}"
  b3="${b3:-0}"

  if [ "$a1" -ne "$b1" ]; then
    [ "$a1" -gt "$b1" ]
    return
  fi
  if [ "$a2" -ne "$b2" ]; then
    [ "$a2" -gt "$b2" ]
    return
  fi
  [ "$a3" -ge "$b3" ]
}

rs_read_cargo_msrv() {
  local cargo_toml="${RS_ROOT_DIR}/src-tauri/Cargo.toml"
  local msrv=""
  if [ -f "$cargo_toml" ]; then
    msrv="$(awk -F'"' '/^rust-version *= *"/ { print $2; exit }' "$cargo_toml")"
  fi
  printf '%s' "${msrv:-1.92}"
}

# Enforces Node.js (^22.12.0 || ^24.0.0 || >=26.0.0) and Rustc >= Cargo.toml rust-version.
rs_verify_toolchains() {
  local node_raw rustc_raw msrv
  local node_maj node_min node_pat
  local rustc_ver

  node_raw="$(node -v 2>/dev/null || true)"
  if [[ "$node_raw" =~ ^v?([0-9]+)\.([0-9]+)\.([0-9]+)$ ]]; then
    node_maj="${BASH_REMATCH[1]}"
    node_min="${BASH_REMATCH[2]}"
    node_pat="${BASH_REMATCH[3]}"
  else
    rs_die "Could not parse Node.js version from 'node -v' (got: '${node_raw}')."
  fi

  local node_ok=0
  if [ "$node_maj" -eq 22 ] && [ "$node_min" -ge 12 ]; then
    node_ok=1
  elif [ "$node_maj" -eq 24 ]; then
    node_ok=1
  elif [ "$node_maj" -ge 26 ]; then
    node_ok=1
  fi

  if [ "$node_ok" -ne 1 ]; then
    rs_die "Unsupported Node.js version '${node_raw}' (${node_maj}.${node_min}.${node_pat}). Required: ^22.12.0 || ^24.0.0 || >=26.0.0."
  fi

  msrv="$(rs_read_cargo_msrv)"
  rustc_raw="$(rustc -V 2>/dev/null || true)"
  if [[ "$rustc_raw" =~ ^rustc[[:space:]]+([0-9]+\.[0-9]+\.[0-9]+) ]]; then
    rustc_ver="${BASH_REMATCH[1]}"
  else
    rs_die "Could not parse Rust version from 'rustc -V' (got: '${rustc_raw}')."
  fi

  if ! rs_semver_ge "$rustc_ver" "$msrv"; then
    rs_die "Unsupported rustc version '${rustc_ver}' (from '${rustc_raw}'). Required: >= ${msrv} (from src-tauri/Cargo.toml rust-version)."
  fi

  rs_log "Verified toolchains: Node.js ${node_raw}, rustc ${rustc_ver} (MSRV >= ${msrv})."
}

# Reads and cross-checks version across package.json, src-tauri/tauri.conf.json, and src-tauri/Cargo.toml.
rs_read_and_verify_version() {
  local pkg_ver tauri_ver cargo_ver

  pkg_ver="$(node -e 'const fs = require("fs"); console.log(JSON.parse(fs.readFileSync(process.argv[1], "utf8")).version);' "${RS_ROOT_DIR}/package.json")"
  tauri_ver="$(node -e 'const fs = require("fs"); console.log(JSON.parse(fs.readFileSync(process.argv[1], "utf8")).version);' "${RS_ROOT_DIR}/src-tauri/tauri.conf.json")"
  cargo_ver="$(awk -F'"' '/^version *= *"/ { print $2; exit }' "${RS_ROOT_DIR}/src-tauri/Cargo.toml")"

  if [ -z "$pkg_ver" ] || [ -z "$tauri_ver" ] || [ -z "$cargo_ver" ]; then
    rs_die "Could not parse version from package.json / tauri.conf.json / Cargo.toml."
  fi

  if [ "$pkg_ver" != "$tauri_ver" ] || [ "$pkg_ver" != "$cargo_ver" ]; then
    rs_die "Version mismatch detected: package.json=${pkg_ver}, tauri.conf.json=${tauri_ver}, Cargo.toml=${cargo_ver}."
  fi

  printf '%s' "$pkg_ver"
}

rs_node_modules_stamp_value() {
  local lock_file="${RS_ROOT_DIR}/package-lock.json"
  local nm_lock_file="${RS_ROOT_DIR}/node_modules/.package-lock.json"
  local lock_sha nm_lock_sha platform

  [ -f "$lock_file" ] || return 1
  lock_sha="$(rs_sha256_file "$lock_file")"
  platform="$(uname -s)-$(uname -m)"
  if [ -f "$nm_lock_file" ]; then
    nm_lock_sha="$(rs_sha256_file "$nm_lock_file")"
  else
    nm_lock_sha="missing"
  fi

  printf 'lock_sha256=%s\nplatform=%s\nnm_lock_sha256=%s\n' "$lock_sha" "$platform" "$nm_lock_sha"
}

# Fails closed (returns non-zero) if node_modules is missing, stale vs package-lock.json,
# modified, or installed on a different OS/architecture.
rs_check_node_modules_integrity() {
  local lock_file="${RS_ROOT_DIR}/package-lock.json"
  local nm_dir="${RS_ROOT_DIR}/node_modules"
  local nm_lock_file="${nm_dir}/.package-lock.json"
  local stamp_file="${nm_dir}/.rapidselect-lock.sha256"
  local expected actual

  [ -f "$lock_file" ] || return 1
  [ -d "$nm_dir" ] || return 1
  [ -f "$nm_lock_file" ] || return 1
  [ -f "$stamp_file" ] || return 1

  expected="$(rs_node_modules_stamp_value)" || return 1
  actual="$(cat "$stamp_file")"
  [ "$actual" = "$expected" ]
}

rs_write_node_modules_stamp() {
  local stamp_file="${RS_ROOT_DIR}/node_modules/.rapidselect-lock.sha256"
  rs_node_modules_stamp_value > "$stamp_file"
}

# Ensures node_modules matches package-lock.json and the current platform.
# By default (RS_FORCE_NPM_CI=1), release builds always run a clean `npm ci`.
# When RS_FORCE_NPM_CI=0, existing node_modules is reused ONLY if integrity matches;
# otherwise `npm ci` runs automatically. Set RS_VERIFY_NODE_MODULES_ONLY=1 to fail closed
# without modifying node_modules.
rs_ensure_node_modules() {
  local lock_file="${RS_ROOT_DIR}/package-lock.json"
  [ -f "$lock_file" ] || rs_die "Missing required lockfile: ${lock_file}"

  if [ "${RS_VERIFY_NODE_MODULES_ONLY:-0}" = "1" ]; then
    if rs_check_node_modules_integrity; then
      rs_log "Verified node_modules matches package-lock.json and current platform."
      return 0
    fi
    rs_die "node_modules is missing, stale, modified, or built for another platform. Run 'npm ci' cleanly."
  fi

  local force_ci="${RS_FORCE_NPM_CI:-1}"
  if [ "$force_ci" = "0" ] && rs_check_node_modules_integrity; then
    rs_log "Verified existing node_modules matches package-lock.json and current platform."
    return 0
  fi

  if [ "$force_ci" = "0" ] && [ -d "${RS_ROOT_DIR}/node_modules" ]; then
    rs_warn "Existing node_modules failed lockfile/platform integrity check; reinstalling cleanly with npm ci..."
  else
    rs_log "Installing frontend dependencies cleanly with npm ci..."
  fi

  (cd "$RS_ROOT_DIR" && npm ci)

  [ -d "${RS_ROOT_DIR}/node_modules" ] || rs_die "npm ci did not produce ${RS_ROOT_DIR}/node_modules."
  [ -f "${RS_ROOT_DIR}/node_modules/.package-lock.json" ] || rs_die "npm ci did not produce ${RS_ROOT_DIR}/node_modules/.package-lock.json."
  rs_write_node_modules_stamp
}

rs_run_prebuild_checks() {
  local strict_audit="${1:-1}"

  rs_log "Running frontend tests, typecheck, and Rust tests/clippy..."
  npm run test
  npm run typecheck
  cargo test --manifest-path "${RS_ROOT_DIR}/src-tauri/Cargo.toml" --locked
  cargo clippy --manifest-path "${RS_ROOT_DIR}/src-tauri/Cargo.toml" --locked --all-targets -- -D warnings

  rs_log "Running dependency security audit..."
  if ! bash "${RS_ROOT_DIR}/scripts/audit-deps.sh"; then
    if [ "$strict_audit" -eq 1 ]; then
      rs_die "Dependency audit failed (pass --allow-audit-warnings to override for local development only)."
    else
      rs_warn "Dependency audit reported issues (continuing because --allow-audit-warnings was explicitly passed)."
    fi
  fi
}

# Parses and validates a comma-separated --bundles list against an allowed CSV list.
# Prints deduplicated canonical bundle names (one per line). Prints nothing for 'none'.
rs_parse_bundles() {
  local raw_csv="$1"
  local allowed_csv="$2"

  local allowed_arr=()
  local raw_arr=()
  local tok trimmed lower a
  local IFS=','

  read -r -a allowed_arr <<< "$allowed_csv"
  read -r -a raw_arr <<< "$raw_csv"

  local result=()
  local saw_none=0
  local saw_other=0

  for tok in "${raw_arr[@]}"; do
    trimmed="${tok#"${tok%%[![:space:]]*}"}"
    trimmed="${trimmed%"${trimmed##*[![:space:]]}"}"
    [ -n "$trimmed" ] || continue
    lower="$(printf '%s' "$trimmed" | tr '[:upper:]' '[:lower:]')"

    if [ "$lower" = "none" ]; then
      saw_none=1
      continue
    fi

    saw_other=1
    if [ "$lower" = "all" ]; then
      for a in "${allowed_arr[@]}"; do
        if ! printf '%s\n' "${result[@]+"${result[@]}"}" | grep -qx "$a"; then
          result+=("$a")
        fi
      done
      continue
    fi

    local valid=0
    for a in "${allowed_arr[@]}"; do
      if [ "$lower" = "$a" ]; then
        valid=1
        break
      fi
    done
    if [ "$valid" -ne 1 ]; then
      rs_die "Unsupported bundle type '${lower}'. Allowed: ${allowed_csv}, all, none."
    fi

    if ! printf '%s\n' "${result[@]+"${result[@]}"}" | grep -qx "$lower"; then
      result+=("$lower")
    fi
  done

  if [ "$saw_none" -eq 1 ] && [ "$saw_other" -eq 1 ]; then
    rs_die "Bundle 'none' cannot be combined with other bundle types."
  fi

  if [ "$saw_none" -eq 1 ]; then
    return 0
  fi

  if [ "${#result[@]}" -eq 0 ]; then
    rs_die "No valid bundles specified in --bundles '${raw_csv}'."
  fi

  printf '%s\n' "${result[@]}"
}

rs_bundle_enabled() {
  local target="$1"
  local parsed_list="$2"
  [ -n "$parsed_list" ] && printf '%s\n' "$parsed_list" | grep -qx "$target"
}

# Writes SHA-256 checksums strictly for the explicit artifact manifest passed as arguments.
rs_write_checksums() {
  local out_dir="$1"
  local checksum_file="$2"
  shift 2

  if [ "$#" -eq 0 ]; then
    rs_die "No release artifacts provided in manifest for ${out_dir}."
  fi

  rs_log "Generating SHA-256 checksums (${checksum_file})..."
  (
    cd "$out_dir"
    rm -f "$checksum_file"

    local f
    for f in "$@"; do
      case "$f" in
        ""|*"/"*|".."|".")
          rs_die "Invalid artifact filename in manifest: '${f}'."
          ;;
      esac
      [ "$f" != "$checksum_file" ] || rs_die "Checksum file '${checksum_file}' must not appear in artifact manifest."
      [ -f "$f" ] || rs_die "Manifest artifact not found in ${out_dir}: '${f}'."
    done

    local sorted_files=()
    while IFS= read -r f; do
      [ -n "$f" ] && sorted_files+=("$f")
    done < <(printf '%s\n' "$@" | LC_ALL=C sort -u)

    if command -v sha256sum >/dev/null 2>&1; then
      sha256sum "${sorted_files[@]}" > "$checksum_file"
    elif command -v shasum >/dev/null 2>&1; then
      shasum -a 256 "${sorted_files[@]}" > "$checksum_file"
    else
      rs_die "Neither sha256sum nor shasum is installed."
    fi
  )
}

# Atomically replaces $out_dir with freshly staged $stage_dir (must be on the same filesystem).
rs_publish_staged_dir() {
  local stage_dir="$1"
  local out_dir="$2"

  while [[ "$out_dir" == */ && "$out_dir" != "/" ]]; do
    out_dir="${out_dir%/}"
  done
  case "$out_dir" in
    ""|"/"|"."|"..")
      rs_die "Refusing unsafe output directory: '${out_dir}'."
      ;;
  esac

  mkdir -p "$(dirname "$out_dir")"
  if [ -e "$out_dir" ]; then
    local backup_dir="${out_dir}.old.$$"
    rm -rf "$backup_dir"
    mv "$out_dir" "$backup_dir"
    if mv "$stage_dir" "$out_dir"; then
      rm -rf "$backup_dir"
    else
      mv "$backup_dir" "$out_dir" || true
      rs_die "Failed to move staged artifacts into ${out_dir}."
    fi
  else
    mv "$stage_dir" "$out_dir"
  fi
}

# Creates a byte-reproducible .tar.gz archive from <source_parent_dir>/<entry_name>.
# Normalizes permissions, timestamps (SOURCE_DATE_EPOCH), ownership, ordering, and gzip headers.
rs_create_reproducible_tar_gz() {
  local source_parent_dir="$1"
  local entry_name="$2"
  local output_tar_gz="$3"

  local target_path="${source_parent_dir}/${entry_name}"
  [ -e "$target_path" ] || rs_die "Archive source not found: ${target_path}"

  rs_require_cmd tar "Install GNU tar."
  rs_require_cmd gzip "Install gzip."

  local epoch="${SOURCE_DATE_EPOCH:-}"
  if [ -z "$epoch" ]; then
    if command -v git >/dev/null 2>&1 && git -C "$RS_ROOT_DIR" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
      epoch="$(git -C "$RS_ROOT_DIR" log -1 --format=%ct 2>/dev/null || printf '1700000000')"
    else
      epoch="1700000000"
    fi
  fi

  if ! [[ "$epoch" =~ ^[0-9]+$ ]]; then
    rs_die "Invalid SOURCE_DATE_EPOCH value '${epoch}' (expected integer Unix timestamp)."
  fi

  # Normalize mode bits regardless of caller umask: 0755 for directories and executables, 0644 for regular files.
  find "$target_path" -type d -exec chmod 0755 {} +
  while IFS= read -r -d '' file_path; do
    if [ -x "$file_path" ]; then
      chmod 0755 "$file_path"
    else
      chmod 0644 "$file_path"
    fi
  done < <(find "$target_path" -type f -print0)

  LC_ALL=C tar \
    --format=gnu \
    --sort=name \
    --mtime="@${epoch}" \
    --owner=0 \
    --group=0 \
    --numeric-owner \
    -C "$source_parent_dir" \
    -cf - "$entry_name" \
    | gzip -n -9 > "$output_tar_gz"
}
