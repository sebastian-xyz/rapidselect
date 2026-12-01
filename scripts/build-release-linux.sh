#!/usr/bin/env bash
# Builds RapidSelect Linux release artifacts (AppImage, .deb, .rpm, portable .tar.gz)
# and writes SHA-256 checksums into release-artifacts/v<version>/linux/.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=scripts/release-common.sh
source "${SCRIPT_DIR}/release-common.sh"

BUNDLES="appimage,deb,rpm"
TARGET_TRIPLE=""
OUT_DIR=""
SKIP_CHECKS=0
STRICT_AUDIT=0
MAKE_TARBALL=1
INSTALL_MODE="ask" # ask | yes | no

usage() {
  cat <<'EOF'
Usage: scripts/build-release-linux.sh [options]

Options:
  --bundles <list>   Comma-separated Tauri bundles (default: appimage,deb,rpm)
                     Examples: deb,rpm | appimage | all
  --target <triple>  Rust target triple (default: host, e.g. x86_64-unknown-linux-gnu)
  --out <dir>        Custom output directory (default: release-artifacts/v<ver>/linux)
  --install          Install locally into ~/.local/bin, ~/.local/share/applications & ~/.local/share/icons without prompting
  --no-install       Skip the local installation prompt at the end
  --no-tarball       Skip building the portable .tar.gz archive
  --skip-checks      Skip unit tests, clippy, and dependency audit before building
  --strict-audit     Fail release build if scripts/audit-deps.sh reports advisories
  -h, --help         Show this help
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --bundles)
      [ "$#" -ge 2 ] || rs_die "--bundles requires a value."
      BUNDLES="$2"
      shift 2
      ;;
    --target)
      [ "$#" -ge 2 ] || rs_die "--target requires a value."
      TARGET_TRIPLE="$2"
      shift 2
      ;;
    --out)
      [ "$#" -ge 2 ] || rs_die "--out requires a value."
      OUT_DIR="$2"
      shift 2
      ;;
    --install)
      INSTALL_MODE="yes"
      shift
      ;;
    --no-install)
      INSTALL_MODE="no"
      shift
      ;;
    --no-tarball)
      MAKE_TARBALL=0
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

if [ "$(uname -s)" != "Linux" ]; then
  rs_die "This script must be run on Linux (detected: $(uname -s))."
fi

cd "$RS_ROOT_DIR"

rs_require_cmd node "Install Node.js 20+."
rs_require_cmd npm "Install npm."
rs_require_cmd cargo "Install Rust via rustup."
rs_require_cmd rustc "Install Rust via rustup."
rs_require_cmd pkg-config "Install pkg-config / pkgconf."

# Check required GTK / WebKit2GTK development headers early
missing_pkgs=()
for pc in webkit2gtk-4.1 gtk+-3.0 libsoup-3.0; do
  if ! pkg-config --exists "$pc"; then
    missing_pkgs+=("$pc")
  fi
done
if [ "${#missing_pkgs[@]}" -gt 0 ]; then
  rs_die "Missing Linux system development libraries (${missing_pkgs[*]}).
  Fedora: sudo dnf install webkit2gtk4.1-devel gtk3-devel libsoup3-devel librsvg2-devel patchelf
  Ubuntu/Debian: sudo apt install libwebkit2gtk-4.1-dev libgtk-3-dev libsoup-3.0-dev librsvg2-dev patchelf
  Arch: sudo pacman -S webkit2gtk-4.1 gtk3 libsoup3 librsvg patchelf"
fi

VERSION="$(rs_read_and_verify_version)"
HOST_ARCH="$(uname -m)"
if [ -n "$TARGET_TRIPLE" ]; then
  ARCH_LABEL="${TARGET_TRIPLE%%-*}"
else
  ARCH_LABEL="$HOST_ARCH"
fi

OUT_DIR="${OUT_DIR:-${RS_ROOT_DIR}/release-artifacts/v${VERSION}/linux}"
rs_log "Building RapidSelect v${VERSION} for Linux (${ARCH_LABEL}, bundles: ${BUNDLES})"

rs_ensure_node_modules

if [ "$SKIP_CHECKS" -eq 0 ]; then
  rs_run_prebuild_checks "$STRICT_AUDIT"
else
  rs_warn "Skipping tests, clippy, and dependency audit (--skip-checks)."
fi

# Prevent linuxdeploy strip failures on modern ELF (.relr.dyn on Fedora/Arch)
# and allow AppImage packaging inside containers / hosts without libfuse2.
export NO_STRIP="${NO_STRIP:-1}"
export APPIMAGE_EXTRACT_AND_RUN="${APPIMAGE_EXTRACT_AND_RUN:-1}"

TAURI_ARGS=(build --bundles "$BUNDLES")
if [ -n "$TARGET_TRIPLE" ]; then
  TAURI_ARGS+=(--target "$TARGET_TRIPLE")
fi

rs_log "Running Tauri release build..."
"${RS_ROOT_DIR}/node_modules/.bin/tauri" "${TAURI_ARGS[@]}" -- --locked

if [ -n "$TARGET_TRIPLE" ]; then
  RELEASE_DIR="${RS_ROOT_DIR}/src-tauri/target/${TARGET_TRIPLE}/release"
else
  RELEASE_DIR="${RS_ROOT_DIR}/src-tauri/target/release"
fi
BUNDLE_DIR="${RELEASE_DIR}/bundle"

mkdir -p "$OUT_DIR"
rm -f "${OUT_DIR}"/*.AppImage "${OUT_DIR}"/*.deb "${OUT_DIR}"/*.rpm "${OUT_DIR}"/*.tar.gz

copy_matches() {
  local pattern_dir="$1"
  local ext="$2"
  [ -d "$pattern_dir" ] || return 0
  local found
  while IFS= read -r -d '' found; do
    cp -f "$found" "$OUT_DIR/"
  done < <(find "$pattern_dir" -maxdepth 1 -type f -name "*.${ext}" -print0)
}

copy_matches "${BUNDLE_DIR}/appimage" "AppImage"
copy_matches "${BUNDLE_DIR}/deb" "deb"
copy_matches "${BUNDLE_DIR}/rpm" "rpm"

# Portable tarball for immutable distros (e.g. Fedora Silverblue/Atomic) & manual installs
if [ "$MAKE_TARBALL" -eq 1 ] && [ -x "${RELEASE_DIR}/rapidselect" ]; then
  TAR_NAME="RapidSelect_${VERSION}_linux_${ARCH_LABEL}.tar.gz"
  STAGE_DIR="$(mktemp -d)"
  trap 'rm -rf "$STAGE_DIR"' EXIT

  PKG_DIR="${STAGE_DIR}/RapidSelect-${VERSION}-linux-${ARCH_LABEL}"
  mkdir -p "$PKG_DIR"
  cp "${RELEASE_DIR}/rapidselect" "${PKG_DIR}/rapidselect"
  chmod 0755 "${PKG_DIR}/rapidselect"
  cp "${RS_ROOT_DIR}/LICENSE" "${PKG_DIR}/LICENSE"
  cp "${RS_ROOT_DIR}/README.md" "${PKG_DIR}/README.md"
  [ -f "${RS_ROOT_DIR}/packaging/rapidselect.desktop" ] && cp "${RS_ROOT_DIR}/packaging/rapidselect.desktop" "${PKG_DIR}/"
  [ -f "${RS_ROOT_DIR}/src-tauri/icons/icon.png" ] && cp "${RS_ROOT_DIR}/src-tauri/icons/icon.png" "${PKG_DIR}/rapidselect.png"

  tar -czf "${OUT_DIR}/${TAR_NAME}" -C "$STAGE_DIR" "RapidSelect-${VERSION}-linux-${ARCH_LABEL}"
fi

rs_write_checksums "$OUT_DIR" "SHA256SUMS-linux-${ARCH_LABEL}.txt"

rs_log "Linux release artifacts ready in ${OUT_DIR}:"
ls -lh "$OUT_DIR"

install_local_linux() {
  local bin_src="${RELEASE_DIR}/rapidselect"
  local desktop_src="${RS_ROOT_DIR}/packaging/rapidselect.desktop"
  local icon_src="${RS_ROOT_DIR}/src-tauri/icons/icon.png"

  local bin_dir="${HOME}/.local/bin"
  local app_dir="${HOME}/.local/share/applications"
  local icon_dir="${HOME}/.local/share/icons"
  local bin_dst="${bin_dir}/rapidselect"
  local desktop_dst="${app_dir}/rapidselect.desktop"
  local icon_dst="${icon_dir}/rapidselect.png"

  [ -x "$bin_src" ] || rs_die "Release binary not found at ${bin_src}."
  [ -f "$desktop_src" ] || rs_die "Desktop file not found at ${desktop_src}."
  [ -f "$icon_src" ] || rs_die "Icon not found at ${icon_src}."

  mkdir -p "$bin_dir" "$app_dir" "$icon_dir"

  # Replace binary atomically so overwriting a currently running RapidSelect avoids ETXTBSY
  local tmp_bin
  tmp_bin="$(mktemp "${bin_dir}/.rapidselect.tmp.XXXXXX")"
  cp "$bin_src" "$tmp_bin"
  chmod 0755 "$tmp_bin"
  mv -f "$tmp_bin" "$bin_dst"

  install -m 0644 "$icon_src" "$icon_dst"

  # Point Exec and Icon to the exact installed user paths so launchers work even without ~/.local/bin in GUI PATH
  local tmp_desktop
  tmp_desktop="$(mktemp "${app_dir}/.rapidselect.desktop.tmp.XXXXXX")"
  awk -v bin="$bin_dst" -v icon="$icon_dst" '
    /^Exec=/ { print "Exec=" bin " %F"; next }
    /^Icon=/ { print "Icon=" icon; next }
    { print }
  ' "$desktop_src" > "$tmp_desktop"
  chmod 0644 "$tmp_desktop"
  mv -f "$tmp_desktop" "$desktop_dst"

  if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$app_dir" >/dev/null 2>&1 || true
  fi

  rs_log "Installed RapidSelect locally:"
  printf '  Binary:  %s\n' "$bin_dst"
  printf '  Desktop: %s\n' "$desktop_dst"
  printf '  Icon:    %s\n' "$icon_dst"

  case ":${PATH}:" in
    *":${bin_dir}:"*) ;;
    *)
      rs_warn "${bin_dir} is not in your current PATH (GUI launcher still works via absolute Exec path)."
      ;;
  esac
}

if [ "$INSTALL_MODE" = "yes" ]; then
  install_local_linux
elif [ "$INSTALL_MODE" = "ask" ]; then
  if [ -t 0 ]; then
    printf '\n'
    read -r -p "Install RapidSelect locally (~/.local/bin/rapidselect, .desktop & icon)? [y/N] " reply
    case "$reply" in
      y|Y|yes|YES|Yes)
        install_local_linux
        ;;
      *)
        rs_log "Local installation skipped."
        ;;
    esac
  else
    rs_log "Non-interactive shell detected — skipping local install prompt (use --install to install automatically)."
  fi
fi
