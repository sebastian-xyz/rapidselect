#!/usr/bin/env bash
# Fail-closed dependency security and policy audit for RapidSelect.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="${RS_ROOT_DIR:-$(cd "${SCRIPT_DIR}/.." && pwd)}"

cd "$ROOT_DIR"

NPM_STATUS=0
echo "==> Running npm audit (Node / Frontend dependencies)..."
if command -v npm >/dev/null 2>&1; then
  npm audit || NPM_STATUS=$?
else
  echo "ERROR: npm is not installed." >&2
  NPM_STATUS=1
fi

echo ""
echo "==> Running cargo audit (RustSec / src-tauri/Cargo.lock)..."
CARGO_STATUS=0
if command -v cargo-audit >/dev/null 2>&1; then
  cargo audit --file src-tauri/Cargo.lock || CARGO_STATUS=$?
else
  echo "ERROR: cargo-audit is not installed (fail-closed)." >&2
  echo "Install it once with: cargo install cargo-audit --locked" >&2
  CARGO_STATUS=1
fi

CHECK_DEPS_STATUS=0
if [ "${RS_SKIP_CHECK_DEPS:-0}" != "1" ]; then
  echo ""
  echo "==> Running check-deps.py --strict (cooldown, parity, yanks & OSV.dev)..."
  if command -v python3 >/dev/null 2>&1; then
    python3 "${ROOT_DIR}/scripts/check-deps.py" --strict || CHECK_DEPS_STATUS=$?
  else
    echo "ERROR: python3 is not installed (required for scripts/check-deps.py --strict)." >&2
    CHECK_DEPS_STATUS=1
  fi
fi

if [ "$NPM_STATUS" -ne 0 ] || [ "$CARGO_STATUS" -ne 0 ] || [ "$CHECK_DEPS_STATUS" -ne 0 ]; then
  exit 1
fi
