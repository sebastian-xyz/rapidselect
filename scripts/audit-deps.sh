#!/usr/bin/env bash
set -euo pipefail

echo "==> Running npm audit (Node / Frontend dependencies)..."
npm audit || NPM_STATUS=$?
NPM_STATUS=${NPM_STATUS:-0}

echo ""
echo "==> Running cargo audit (RustSec / src-tauri/Cargo.lock)..."
CARGO_STATUS=0
if command -v cargo-audit >/dev/null 2>&1; then
  cargo audit --file src-tauri/Cargo.lock || CARGO_STATUS=$?
else
  echo "Notice: cargo-audit is not installed yet."
  echo "Install it once with: cargo install cargo-audit --locked"
fi

if [ "$NPM_STATUS" -ne 0 ] || [ "$CARGO_STATUS" -ne 0 ]; then
  exit 1
fi
