<div align="center">
  <img src="public/icon.png" alt="RapidSelect" width="96" />
  <h1>RapidSelect</h1>
  <p>A lightweight, ultra-fast, folder-based image selector and culling companion for the <a href="https://github.com/CyberTimon/RapidRAW"><strong>RapidRAW</strong></a> ecosystem (alongside <a href="https://github.com/on370/rapidready">RapidReady</a>).</p>
</div>

Open a folder, cull photos one-handed with arrow keys (with smart **RAW+JPG pairing**), flag shots natively via `.rrdata` sidecars, and jump straight into **RapidRAW** for editing — completely catalog-free.

<p align="center">
  <img src="docs/screenshot-loupe.png" alt="RapidSelect loupe view with RAW+JPG pairing, collapsed series stacks, and culling toolbar" width="100%" />
</p>

## Features

- **Zero-Catalog / Folder-First & Immich Library:** Open local folders via CLI (`rapidselect /path/to/folder`), folder dialog, or drag & drop — or browse **Immich albums**, **timeline months**, and **photos not in any album** directly.
- **RapidRAW-Compatible Immich Integration:**
  - Requires Immich ≥ v2.5.0 and syncs flags, star ratings, and color labels using the same Immich metadata key (`"rapidraw"`) as RapidRAW.
  - Automatically resolves Immich RAW+JPG stacks for Smart Pair, supports Immich Trash, album batch actions and direct RapidRAW hand-off.
- **Automatic Image Stacks & Series Detection:**
  - Detects related photo bursts and series via numeric EXIF, 64×64 phase correlation, and temporally constrained average-linkage clustering.
  - **Collapsed stacks in the filmstrip** (`S` to toggle) with automatic in-place expansion of the active series, progress counters, **live sensitivity slider**, and **shooting profiles** (*General / Landscape / Portrait / Street*) with a one-time first-launch selector.
  - **Series Compare View (`C`):** Shows up to 9 images of a series side-by-side with synchronized zoom & pan (`Z`) 
  - **"Reject rest of series" (`Shift+R`)** with full undo support.
  - **HDR Exposure Brackets & Focus Stacks:**
    - Automatic suggestions and manual tagging in Grid view
    - Confirmed sets are saved in a RapidRAW-compatible `series:<kind>:<id>` tag in `.rrdata`, Immich `"rapidraw"`, and optional XMP (`dc:subject`).
- **Smart RAW+JPG Pairing & View Modes:**
  - **RAW+JPG (`Smart Pair`):** Displays each shot once, uses the companion JPG for instant preview, and writes `.rrdata` flags specifically to the **RAW file** by default (optionally mirrored to the JPG as well).
  - **RAW:** Shows RAW files only (fast Pure-Rust embedded JPEG extraction for ARW, CR2, CR3, NEF, RAF, ORF, RW2, DNG, PEF, …).
  - **JPG:** Shows JPG/PNG/WebP/TIFF only.
  - **All:** Displays every file separately without pairing.
- **RapidRAW-Compatible `.rrdata` Sidecars:**
  - Atomically writes `flag` (`"pick"` / `"reject"`), `rating` (`0–5`), and color labels (`"color:*"`) into `<filename>.<ext>.rrdata`.
  - Preserves existing RapidRAW edits (`adjustments`, `exif`, `tags`) and RapidReady metadata untouched.
  - Optional **`.xmp` dual-sync** (compatible with RapidRAW XMP sync, RapidReady, darktable, and Lightroom).
- **Live Synchronization:** Automatically detects external sidecar changes via filesystem watching.
- **Direct Hand-Off & Batch Actions:**
  - Open the current photo (`E`) or folder (`Shift+E`) directly in RapidRAW.
  - Collect picked photos (including sidecars) into a subfolder via **Symlink**, **Copy**, or **Move**, or copy file paths for `RapidRAW export`.
- **Views & Inspection:** Loupe with 100% (1:1) zoom & pan, virtualized filmstrip, virtualized grid with multi-select, 2-photo & series compare view (`C`) with sync zoom, highlight/shadow clipping (`H`), focus peaking (`O`), and EXIF HUD + live RGB histogram (`I`).

## Keyboard Shortcuts

| Key | Action |
| :--- | :--- |
| `←` / `→` or `J` / `K` | Previous / Next photo |
| `Shift + ← / →` | Previous / Next picked photo |
| `Ctrl/Cmd + ← / →` | Previous / Next series (jump by stack) |
| `↑` *(Loupe/Compare)* / `P` / `Space` | **Pick** (`pick` → `.rrdata`) |
| `↓` *(Loupe/Compare)* / `R` | **Reject** (`reject` → `.rrdata`) |
| `Shift + R` | **Reject rest of series** (all unpicked shots, undoable) |
| `Del` / `X` | **Move to Trash** (including sidecars) |
| `U` | Clear flag |
| `1`–`5` / `0` | Set / clear star rating |
| `6`–`9` | Color label (Red, Yellow, Green, Blue) |
| `A` | Toggle Auto-Advance |
| `Z` / Click / Scroll Wheel | 100% (1:1) zoom & smooth zoom with minimap |
| `H` | Toggle highlight/shadow clipping |
| `O` | Toggle focus peaking (sharpness check) |
| `G` | Toggle Grid / Loupe view |
| `C` | Toggle Series Compare (2–9 photos) / 2-Photo Compare |
| `S` | Toggle collapsed / expanded filmstrip stacks |
| `Enter` | Confirm active HDR / Focus-Stack suggestion |
| `F` | Filter: Picked only ↔ All |
| `I` | Toggle EXIF info & RGB histogram |
| `L` / `F11` | Lights Out (hide bars) / Fullscreen |
| `T` | Toggle filmstrip |
| `E` / `Shift+E` | Open current photo / folder in RapidRAW |
| `Ctrl+Z` / `Ctrl+Y` | Undo / Redo |
| `Ctrl+O` | Open folder |
| `?` | Keyboard shortcuts help |


## Development & Build

Prerequisites: **Rust >= 1.92** (`cargo`), **Node.js >= 22.12.0** (`^22.12.0 || ^24.0.0 || >=26.0.0`, `npm >= 10.9.0`), and on Linux the Tauri v2 system packages (`webkit2gtk-4.1`, `gtk+-3.0`, `libsoup-3.0`).

```bash
# Install dependencies (use `npm ci` for reproducible & release builds)
npm ci

# Start development mode
npm run tauri dev

# Launch directly with a photo folder
npm run tauri dev -- -- /path/to/your/photos

# Run tests & lints
npm run test
npm run typecheck
npm run build
cargo test --manifest-path src-tauri/Cargo.toml
cargo clippy --manifest-path src-tauri/Cargo.toml --all-targets -- -D warnings

# Security & dependency checks
npm run audit:deps                             # npm audit + RustSec cargo-audit + check-deps --strict
npm run check:deps                             # 14-day cooldown, eligible updates, Tauri parity, yanks & OSV.dev

# Release builds incl. checks & SHA-256 checksums
# Output: release-artifacts/v<version>/linux/<arch>/ or release-artifacts/v<version>/macos/<arch>/
npm run release:linux                          # AppImage + .deb + .rpm + reproducible portable .tar.gz
npm run release:linux -- --bundles deb,rpm     # Only .deb & .rpm
npm run release:macos                          # Universal (.dmg + .app.zip, run on macOS)
npm run release:macos -- --arch arm64          # Apple Silicon only (faster local build)
```

For signed & notarized macOS releases, `scripts/build-release-macos.sh` recognizes the standard Tauri v2 environment variables (`APPLE_SIGNING_IDENTITY`, plus `APPLE_API_KEY`/`APPLE_API_ISSUER`/`APPLE_API_KEY_PATH` or `APPLE_ID`/`APPLE_PASSWORD`/`APPLE_TEAM_ID`; pass `--require-signed` to require a valid Developer ID certificate, notarization credentials, and post-build `codesign`, `spctl`, and `xcrun stapler validate` verification). All release scripts enforce strict dependency audits by default (pass `--allow-audit-warnings` only for local overrides) and support `--help`, `--skip-checks`, and `--strict-audit`.

### Dependency & Security Policy
- New dependencies are only adopted once they have a **minimum release age of 14 days** (except for critical security fixes), e.g. `npm install --save-exact --before="$(date -u -d '14 days ago' +%Y-%m-%d)" <package>`.
- Check eligible updates, cooldown compliance, Tauri Rust/JS parity, yanked crates, and live OSV.dev advisories with `npm run check:deps` (supports `--all-npm`, `--strict`, `--json`, and `--cooldown-days N`).
- Regular security audits run via `npm run audit:deps` (fail-closed):
  - `npm audit` + `cargo audit` against RustSec + `python3 scripts/check-deps.py --strict`
  - install `cargo-audit` once with `cargo install cargo-audit --locked`.


## License

Released under the **GNU Affero General Public License v3.0 (AGPL-3.0)** — see [LICENSE](LICENSE).
