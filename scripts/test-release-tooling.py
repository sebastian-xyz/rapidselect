#!/usr/bin/env python3
"""Offline automated test suite for RapidSelect release & dependency tooling (WP-07: RS-072..RS-078)."""

from __future__ import annotations

import datetime as dt
import gzip
import hashlib
import importlib.util
import io
import json
import os
import re
import shutil
import stat
import struct
import subprocess
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path
from unittest import mock

REPO_ROOT = Path(__file__).resolve().parent.parent
SCRIPTS_DIR = REPO_ROOT / "scripts"
RELEASE_COMMON = SCRIPTS_DIR / "release-common.sh"
AUDIT_DEPS = SCRIPTS_DIR / "audit-deps.sh"
BUILD_LINUX = SCRIPTS_DIR / "build-release-linux.sh"
BUILD_MACOS = SCRIPTS_DIR / "build-release-macos.sh"
CHECK_DEPS_PATH = SCRIPTS_DIR / "check-deps.py"


def load_check_deps_module():
    spec = importlib.util.spec_from_file_location("rapidselect_check_deps", CHECK_DEPS_PATH)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def make_executable(path: Path, content: str) -> Path:
    path.write_text(content, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    return path


def run_bash(script: str, env: dict[str, str] | None = None, cwd: Path | None = None) -> subprocess.CompletedProcess[str]:
    merged_env = os.environ.copy()
    if env:
        merged_env.update(env)
    return subprocess.run(
        ["bash", "-euo", "pipefail", "-c", script],
        capture_output=True,
        text=True,
        env=merged_env,
        cwd=str(cwd or REPO_ROOT),
    )


def sha256_file(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


class TestRS072NodeModulesIntegrity(unittest.TestCase):
    def _setup_fake_repo(self, tmp: Path) -> tuple[Path, Path, Path]:
        repo = tmp / "repo"
        repo.mkdir()
        (repo / "package-lock.json").write_text('{"name":"rapidselect","lockfileVersion":3}\n', encoding="utf-8")

        bin_dir = tmp / "bin"
        bin_dir.mkdir()
        log_file = tmp / "npm.log"
        make_executable(
            bin_dir / "npm",
            f"""#!/usr/bin/env bash
set -euo pipefail
printf '%s\\n' "$*" >> "{log_file}"
if [ "${{1:-}}" = "ci" ]; then
  mkdir -p node_modules
  printf '{{"packages":{{}}}}\\n' > node_modules/.package-lock.json
  exit 0
fi
exit 0
""",
        )
        return repo, bin_dir, log_file

    def test_default_always_runs_npm_ci_and_stamps(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            repo, bin_dir, log_file = self._setup_fake_repo(Path(td))
            (repo / "node_modules").mkdir()
            (repo / "node_modules" / ".package-lock.json").write_text("stale", encoding="utf-8")

            env = {
                "RS_ROOT_DIR": str(repo),
                "PATH": f"{bin_dir}:{os.environ['PATH']}",
            }
            res = run_bash(f'source "{RELEASE_COMMON}"; rs_ensure_node_modules', env=env)
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual(log_file.read_text(encoding="utf-8").splitlines(), ["ci"])
            self.assertTrue((repo / "node_modules" / ".rapidselect-lock.sha256").is_file())

    def test_detects_stale_tampered_and_foreign_node_modules(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            repo, bin_dir, log_file = self._setup_fake_repo(Path(td))
            env = {
                "RS_ROOT_DIR": str(repo),
                "RS_FORCE_NPM_CI": "0",
                "PATH": f"{bin_dir}:{os.environ['PATH']}",
            }

            # Initial install creates valid stamp
            res = run_bash(f'source "{RELEASE_COMMON}"; rs_ensure_node_modules', env=env)
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual(len(log_file.read_text(encoding="utf-8").splitlines()), 1)

            # Second call with unchanged lockfile & platform reuses node_modules
            res = run_bash(f'source "{RELEASE_COMMON}"; rs_ensure_node_modules', env=env)
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual(len(log_file.read_text(encoding="utf-8").splitlines()), 1)

            # Modify package-lock.json -> must re-run npm ci
            (repo / "package-lock.json").write_text('{"name":"rapidselect","lockfileVersion":3,"updated":true}\n', encoding="utf-8")
            res = run_bash(f'source "{RELEASE_COMMON}"; rs_ensure_node_modules', env=env)
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual(len(log_file.read_text(encoding="utf-8").splitlines()), 2)

            # Tamper with node_modules/.package-lock.json -> verify-only must fail closed
            (repo / "node_modules" / ".package-lock.json").write_text("tampered", encoding="utf-8")
            verify_env = dict(env, RS_VERIFY_NODE_MODULES_ONLY="1")
            res = run_bash(f'source "{RELEASE_COMMON}"; rs_ensure_node_modules', env=verify_env)
            self.assertNotEqual(res.returncode, 0)
            self.assertEqual(len(log_file.read_text(encoding="utf-8").splitlines()), 2)

            # Normal RS_FORCE_NPM_CI=0 run must repair tampered node_modules via npm ci
            res = run_bash(f'source "{RELEASE_COMMON}"; rs_ensure_node_modules', env=env)
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual(len(log_file.read_text(encoding="utf-8").splitlines()), 3)

            # Simulate foreign-platform stamp -> must re-run npm ci
            stamp_path = repo / "node_modules" / ".rapidselect-lock.sha256"
            stamp_text = stamp_path.read_text(encoding="utf-8")
            stamp_path.write_text(
                "\n".join(
                    "platform=ForeignOS-ppc64" if line.startswith("platform=") else line
                    for line in stamp_text.splitlines()
                )
                + "\n",
                encoding="utf-8",
            )
            res = run_bash(f'source "{RELEASE_COMMON}"; rs_ensure_node_modules', env=env)
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual(len(log_file.read_text(encoding="utf-8").splitlines()), 4)


class TestRS073ToolchainPins(unittest.TestCase):
    def test_project_pin_files(self) -> None:
        pkg = json.loads((REPO_ROOT / "package.json").read_text(encoding="utf-8"))
        self.assertEqual(pkg["engines"]["node"], "^22.12.0 || ^24.0.0 || >=26.0.0")
        self.assertEqual(pkg["engines"]["npm"], ">=10.9.0")
        self.assertEqual(pkg["packageManager"], "npm@10.9.9")
        self.assertEqual(pkg["dependencies"]["@tanstack/react-virtual"], "^3.14.32")
        self.assertEqual(pkg["dependencies"]["lucide-react"], "^1.88.0")

        toolchain = (REPO_ROOT / "rust-toolchain.toml").read_text(encoding="utf-8")
        self.assertIn('channel = "stable"', toolchain)
        self.assertIn('"rustfmt"', toolchain)
        self.assertIn('"clippy"', toolchain)

        cargo_toml = (REPO_ROOT / "src-tauri" / "Cargo.toml").read_text(encoding="utf-8")
        self.assertIn('rust-version = "1.92"', cargo_toml)

    def _run_verify(self, node_ver: str, rustc_ver: str) -> subprocess.CompletedProcess[str]:
        with tempfile.TemporaryDirectory() as td:
            bin_dir = Path(td) / "bin"
            bin_dir.mkdir()
            make_executable(bin_dir / "node", f"#!/usr/bin/env bash\necho '{node_ver}'\n")
            make_executable(bin_dir / "rustc", f"#!/usr/bin/env bash\necho 'rustc {rustc_ver} (abc1234 2026-01-01)'\n")
            env = {
                "RS_ROOT_DIR": str(REPO_ROOT),
                "PATH": f"{bin_dir}:{os.environ['PATH']}",
            }
            return run_bash(f'source "{RELEASE_COMMON}"; rs_verify_toolchains', env=env)

    def test_rejects_incompatible_toolchains(self) -> None:
        for node_ver, rustc_ver in [
            ("v20.19.0", "1.99.1"),
            ("v22.11.0", "1.99.1"),
            ("v23.0.0", "1.99.1"),
            ("v25.1.0", "1.99.1"),
            ("v22.12.0", "1.91.0"),
            ("v24.0.0", "1.91.9"),
        ]:
            with self.subTest(node=node_ver, rustc=rustc_ver):
                res = self._run_verify(node_ver, rustc_ver)
                self.assertNotEqual(res.returncode, 0, f"Expected failure for {node_ver} / {rustc_ver}")

    def test_accepts_compatible_toolchains(self) -> None:
        for node_ver, rustc_ver in [
            ("v22.12.0", "1.92.0"),
            ("v22.23.4", "1.99.1"),
            ("v24.0.0", "1.92.0"),
            ("v26.0.0", "1.95.0"),
        ]:
            with self.subTest(node=node_ver, rustc=rustc_ver):
                res = self._run_verify(node_ver, rustc_ver)
                self.assertEqual(res.returncode, 0, f"Unexpected failure for {node_ver} / {rustc_ver}: {res.stderr}")


class TestRS074ViteWebViewTarget(unittest.TestCase):
    def test_vite_config_aligns_webview_targets(self) -> None:
        cfg = (REPO_ROOT / "vite.config.ts").read_text(encoding="utf-8")
        self.assertIn('TAURI_ENV_PLATFORM', cfg)
        self.assertIn('"chrome105"', cfg)
        self.assertIn('"safari14"', cfg)
        self.assertIn("target: webviewTarget", cfg)
        self.assertIn("cssTarget: webviewTarget", cfg)
        self.assertIn("TAURI_ENV_DEBUG", cfg)


class TestRS075BundleFilteringAndChecksums(unittest.TestCase):
    def test_parse_bundles(self) -> None:
        res = run_bash(f'source "{RELEASE_COMMON}"; rs_parse_bundles " deb , RPM , deb " "appimage,deb,rpm"')
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(res.stdout.splitlines(), ["deb", "rpm"])

        res_all = run_bash(f'source "{RELEASE_COMMON}"; rs_parse_bundles "ALL" "appimage,deb,rpm"')
        self.assertEqual(res_all.returncode, 0, res_all.stderr)
        self.assertEqual(res_all.stdout.splitlines(), ["appimage", "deb", "rpm"])

        res_none = run_bash(f'source "{RELEASE_COMMON}"; rs_parse_bundles "none" "appimage,deb,rpm"')
        self.assertEqual(res_none.returncode, 0, res_none.stderr)
        self.assertEqual(res_none.stdout.strip(), "")

        res_bad = run_bash(f'source "{RELEASE_COMMON}"; rs_parse_bundles "none,deb" "appimage,deb,rpm"')
        self.assertNotEqual(res_bad.returncode, 0)

        res_unknown = run_bash(f'source "{RELEASE_COMMON}"; rs_parse_bundles "msi" "appimage,deb,rpm"')
        self.assertNotEqual(res_unknown.returncode, 0)

    def test_manifest_only_checksums_ignore_stale_files(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            out_dir = Path(td)
            (out_dir / "RapidSelect_0.3.1_amd64.deb").write_bytes(b"deb-content")
            (out_dir / "RapidSelect_0.3.1_linux_x86_64.tar.gz").write_bytes(b"tar-content")
            (out_dir / "RapidSelect_0.2.0_amd64.AppImage").write_bytes(b"stale-appimage")
            (out_dir / "SHA256SUMS-linux-old.txt").write_text("stale-checksum\n", encoding="utf-8")

            res = run_bash(
                f'source "{RELEASE_COMMON}"; '
                f'rs_write_checksums "{out_dir}" "SHA256SUMS-linux-x86_64.txt" '
                f'"RapidSelect_0.3.1_amd64.deb" "RapidSelect_0.3.1_linux_x86_64.tar.gz"'
            )
            self.assertEqual(res.returncode, 0, res.stderr)

            sums_text = (out_dir / "SHA256SUMS-linux-x86_64.txt").read_text(encoding="utf-8")
            lines = sums_text.splitlines()
            self.assertEqual(len(lines), 2)
            self.assertIn("RapidSelect_0.3.1_amd64.deb", sums_text)
            self.assertIn("RapidSelect_0.3.1_linux_x86_64.tar.gz", sums_text)
            self.assertNotIn("0.2.0", sums_text)
            self.assertNotIn("SHA256SUMS-linux-old.txt", sums_text)

    def test_publish_staged_dir_removes_stale_prior_output(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            out_dir = root / "release-artifacts" / "v0.3.1" / "linux" / "x86_64"
            out_dir.mkdir(parents=True)
            (out_dir / "RapidSelect_0.1.0_stale.rpm").write_bytes(b"old")

            stage_dir = root / "release-artifacts" / "v0.3.1" / "linux" / ".stage"
            stage_dir.mkdir(parents=True)
            (stage_dir / "RapidSelect_0.3.1.deb").write_bytes(b"new")

            res = run_bash(f'source "{RELEASE_COMMON}"; rs_publish_staged_dir "{stage_dir}" "{out_dir}"')
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual(sorted(p.name for p in out_dir.iterdir()), ["RapidSelect_0.3.1.deb"])

            # Trailing slash on an existing --out directory must normalize cleanly instead of failing mv
            stage_dir2 = root / "release-artifacts" / "v0.3.1" / "linux" / ".stage2"
            stage_dir2.mkdir(parents=True)
            (stage_dir2 / "RapidSelect_0.3.1.AppImage").write_bytes(b"new2")
            res2 = run_bash(f'source "{RELEASE_COMMON}"; rs_publish_staged_dir "{stage_dir2}" "{out_dir}/"')
            self.assertEqual(res2.returncode, 0, res2.stderr)
            self.assertEqual(sorted(p.name for p in out_dir.iterdir()), ["RapidSelect_0.3.1.AppImage"])

            # Unsafe target paths must be rejected
            for bad_target in ["/", ".", ".."]:
                bad_stage = root / f".stage_bad_{abs(hash(bad_target))}"
                bad_stage.mkdir(parents=True, exist_ok=True)
                res_bad = run_bash(f'source "{RELEASE_COMMON}"; rs_publish_staged_dir "{bad_stage}" "{bad_target}"')
                self.assertNotEqual(res_bad.returncode, 0)


class TestRS076MacOSSigningVerification(unittest.TestCase):
    def _create_mock_macos_tools(
        self,
        bin_dir: Path,
        codesign_verify_rc: int = 0,
        codesign_info: str = "Authority=Developer ID Application: RapidSelect (TEAM123456)\n",
        spctl_rc: int = 0,
        stapler_rc: int = 0,
    ) -> None:
        make_executable(
            bin_dir / "codesign",
            f"""#!/usr/bin/env bash
if [ "${{1:-}}" = "--verify" ]; then
  exit {codesign_verify_rc}
fi
if [ "${{1:-}}" = "-dvv" ]; then
  printf '%s' "{codesign_info}" >&2
  exit 0
fi
exit 1
""",
        )
        make_executable(bin_dir / "spctl", f"#!/usr/bin/env bash\nexit {spctl_rc}\n")
        make_executable(
            bin_dir / "xcrun",
            f"""#!/usr/bin/env bash
if [ "${{1:-}}" = "stapler" ] && [ "${{2:-}}" = "validate" ]; then
  exit {stapler_rc}
fi
exit 1
""",
        )

    def _run_verify_signing(self, tmp: Path, extra_env: dict[str, str], with_dmg: bool = False) -> subprocess.CompletedProcess[str]:
        app_path = tmp / "RapidSelect.app"
        app_path.mkdir(exist_ok=True)
        cmd = ["bash", str(BUILD_MACOS), "--require-signed", "--verify-signing-only", str(app_path)]
        if with_dmg:
            dmg_path = tmp / "RapidSelect.dmg"
            dmg_path.write_bytes(b"dmg")
            cmd.extend(["--dmg", str(dmg_path)])

        clean_env = {
            "PATH": extra_env.get("PATH", os.environ["PATH"]),
            "HOME": os.environ.get("HOME", str(tmp)),
        }
        for k, v in extra_env.items():
            if k != "PATH":
                clean_env[k] = v

        return subprocess.run(cmd, capture_output=True, text=True, env=clean_env)

    def test_no_quarantine_bypass_hint(self) -> None:
        content = BUILD_MACOS.read_text(encoding="utf-8")
        self.assertNotIn("xattr -dr com.apple.quarantine", content)

    def test_rejects_missing_adhoc_and_incomplete_credentials(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            bin_dir = tmp / "bin"
            bin_dir.mkdir()
            self._create_mock_macos_tools(bin_dir)
            p8 = tmp / "AuthKey_TEST.p8"
            p8.write_text("KEY", encoding="utf-8")
            base_path = f"{bin_dir}:{os.environ['PATH']}"

            bad_cases = [
                # Missing identity
                {"PATH": base_path},
                # Whitespace-only identity
                {"PATH": base_path, "APPLE_SIGNING_IDENTITY": "   "},
                # Ad-hoc '-'
                {
                    "PATH": base_path,
                    "APPLE_SIGNING_IDENTITY": "-",
                    "APPLE_API_KEY": "KEY123",
                    "APPLE_API_ISSUER": "ISS123",
                    "APPLE_API_KEY_PATH": str(p8),
                },
                # Valid Developer ID, missing notarization credentials
                {
                    "PATH": base_path,
                    "APPLE_SIGNING_IDENTITY": "Developer ID Application: RapidSelect (TEAM123456)",
                },
                # Partial API credentials
                {
                    "PATH": base_path,
                    "APPLE_SIGNING_IDENTITY": "Developer ID Application: RapidSelect (TEAM123456)",
                    "APPLE_API_KEY": "KEY123",
                },
                # Non-existent APPLE_API_KEY_PATH
                {
                    "PATH": base_path,
                    "APPLE_SIGNING_IDENTITY": "Developer ID Application: RapidSelect (TEAM123456)",
                    "APPLE_API_KEY": "KEY123",
                    "APPLE_API_ISSUER": "ISS123",
                    "APPLE_API_KEY_PATH": str(tmp / "missing.p8"),
                },
                # Partial Apple ID credentials
                {
                    "PATH": base_path,
                    "APPLE_SIGNING_IDENTITY": "Developer ID Application: RapidSelect (TEAM123456)",
                    "APPLE_ID": "dev@example.com",
                    "APPLE_TEAM_ID": "TEAM123456",
                },
            ]
            for idx, env_vars in enumerate(bad_cases):
                with self.subTest(case=idx):
                    res = self._run_verify_signing(tmp, env_vars)
                    self.assertNotEqual(res.returncode, 0, f"Case {idx} should fail")

    def test_codesign_spctl_and_stapler_pass_and_fail_paths(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            p8 = tmp / "AuthKey_TEST.p8"
            p8.write_text("KEY", encoding="utf-8")

            valid_creds = {
                "APPLE_SIGNING_IDENTITY": "Developer ID Application: RapidSelect (TEAM123456)",
                "APPLE_API_KEY": "KEY123",
                "APPLE_API_ISSUER": "ISS123",
                "APPLE_API_KEY_PATH": str(p8),
            }

            # Pass path (with .app + .dmg)
            bin_ok = tmp / "bin_ok"
            bin_ok.mkdir()
            self._create_mock_macos_tools(bin_ok)
            res = self._run_verify_signing(tmp, dict(valid_creds, PATH=f"{bin_ok}:{os.environ['PATH']}"), with_dmg=True)
            self.assertEqual(res.returncode, 0, res.stderr)

            # Fail: ad-hoc signature reported by codesign -dvv
            bin_adhoc = tmp / "bin_adhoc"
            bin_adhoc.mkdir()
            self._create_mock_macos_tools(bin_adhoc, codesign_info="Signature=adhoc\n")
            res = self._run_verify_signing(tmp, dict(valid_creds, PATH=f"{bin_adhoc}:{os.environ['PATH']}"))
            self.assertNotEqual(res.returncode, 0)

            # Fail: spctl fails
            bin_spctl = tmp / "bin_spctl"
            bin_spctl.mkdir()
            self._create_mock_macos_tools(bin_spctl, spctl_rc=3)
            res = self._run_verify_signing(tmp, dict(valid_creds, PATH=f"{bin_spctl}:{os.environ['PATH']}"))
            self.assertNotEqual(res.returncode, 0)

            # Fail: xcrun stapler validate fails
            bin_stapler = tmp / "bin_stapler"
            bin_stapler.mkdir()
            self._create_mock_macos_tools(bin_stapler, stapler_rc=65)
            res = self._run_verify_signing(tmp, dict(valid_creds, PATH=f"{bin_stapler}:{os.environ['PATH']}"), with_dmg=True)
            self.assertNotEqual(res.returncode, 0)


class TestRS077FailClosedAudits(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.mod = load_check_deps_module()

    def test_audit_deps_fails_closed_when_cargo_audit_missing(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            bin_dir = Path(td) / "bin"
            bin_dir.mkdir()
            make_executable(bin_dir / "npm", "#!/usr/bin/env bash\nexit 0\n")
            # Symlink essential POSIX utilities except cargo-audit
            for tool in ("bash", "dirname", "pwd"):
                src = subprocess.check_output(["which", tool], text=True).strip()
                os.symlink(src, bin_dir / tool)

            env = {
                "PATH": str(bin_dir),
                "RS_SKIP_CHECK_DEPS": "1",
            }
            res = subprocess.run(["bash", str(AUDIT_DEPS)], capture_output=True, text=True, env=env)
            self.assertNotEqual(res.returncode, 0, "audit-deps.sh must fail closed when cargo-audit is missing")
            self.assertIn("cargo-audit is not installed", res.stderr)

    def test_audit_deps_passes_when_mocked_tools_succeed(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            bin_dir = Path(td) / "bin"
            bin_dir.mkdir()
            make_executable(bin_dir / "npm", "#!/usr/bin/env bash\nexit 0\n")
            make_executable(bin_dir / "cargo-audit", "#!/usr/bin/env bash\nexit 0\n")
            make_executable(bin_dir / "cargo", "#!/usr/bin/env bash\nexit 0\n")

            env = os.environ.copy()
            env["PATH"] = f"{bin_dir}:{os.environ['PATH']}"
            env["RS_SKIP_CHECK_DEPS"] = "1"
            res = subprocess.run(["bash", str(AUDIT_DEPS)], capture_output=True, text=True, env=env)
            self.assertEqual(res.returncode, 0, res.stderr)

    def _base_clean_report(self) -> dict:
        return {
            "npmDirect": [{"name": "react", "lockedTooNew": False, "lockedYanked": False}],
            "npmTransitiveTooNew": [],
            "cargoDirect": [{"name": "serde", "lockedTooNew": False, "lockedYanked": False}],
            "cargoYanked": [],
            "tauriParityMismatches": [],
            "security": {
                "npmAuditTotal": 0,
                "npmAuditLow": 0,
                "npmAuditModerate": 0,
                "npmAuditHigh": 0,
                "npmAuditCritical": 0,
                "npmAuditPolicyRelevant": 0,
                "npmAuditHighOrCritical": 0,
                "npmAuditError": None,
                "osvNpm": [],
                "osvCargo": [],
            },
            "errors": {
                "npmDirect": [],
                "npmTransitive": [],
                "cargoDirect": [],
                "cargoYanks": [],
                "osvNpm": [],
                "osvCargo": [],
                "npmAudit": [],
            },
        }

    def test_clean_report_passes_strict(self) -> None:
        self.assertEqual(self.mod.evaluate_strict_failures(self._base_clean_report()), [])

    def test_npm_and_cargo_network_errors_fail_closed(self) -> None:
        cutoff = dt.datetime(2026, 1, 1, tzinfo=dt.timezone.utc)
        with mock.patch.object(self.mod, "http_json", side_effect=OSError("offline")), mock.patch.object(
            self.mod.subprocess, "check_output", side_effect=OSError("npm offline")
        ):
            npm_rows, npm_errs = self.mod.check_npm_direct(["react"], {"react": "19.1.0"}, cutoff, 14)
            cargo_rows, cargo_errs = self.mod.check_cargo_direct({"serde": "1.0"}, [("serde", "1.0.228")], cutoff, 14)

        self.assertTrue(npm_errs)
        self.assertTrue(cargo_errs)
        self.assertIn("fetchError", npm_rows[0])
        self.assertIn("fetchError", cargo_rows[0])

        report = self._base_clean_report()
        report["errors"]["npmDirect"] = npm_errs
        self.assertTrue(self.mod.evaluate_strict_failures(report))

        report2 = self._base_clean_report()
        report2["errors"]["cargoDirect"] = cargo_errs
        self.assertTrue(self.mod.evaluate_strict_failures(report2))

    def test_yank_errors_and_osv_errors_fail_closed(self) -> None:
        with mock.patch.object(self.mod.urllib.request, "urlopen", side_effect=OSError("index down")):
            yanked, yank_errs = self.mod.check_cargo_yanks([("serde", "1.0.228")])
        self.assertEqual(yanked, [])
        self.assertTrue(yank_errs)

        report = self._base_clean_report()
        report["errors"]["cargoYanks"] = yank_errs
        self.assertTrue(self.mod.evaluate_strict_failures(report))

        with mock.patch.object(self.mod, "http_json", side_effect=OSError("osv down")):
            osv_hits, osv_errs = self.mod.query_osv("crates.io", [("serde", "1.0.228")])
        self.assertEqual(osv_hits, [])
        self.assertTrue(osv_errs)

        report2 = self._base_clean_report()
        report2["errors"]["osvCargo"] = osv_errs
        self.assertTrue(self.mod.evaluate_strict_failures(report2))

    def test_npm_audit_failures_and_all_severities_fail_closed(self) -> None:
        # 1. Tool/network error -> error string + -1 -> must fail closed
        fake_err_proc = subprocess.CompletedProcess(
            args=["npm", "audit", "--json"],
            returncode=1,
            stdout=json.dumps({"error": {"code": "ENOTFOUND", "summary": "offline"}}),
            stderr="",
        )
        with mock.patch.object(self.mod.subprocess, "run", return_value=fake_err_proc):
            res = self.mod.run_npm_audit()
        self.assertEqual(res["total"], -1)
        self.assertIsNotNone(res["error"])

        report_err = self._base_clean_report()
        report_err["security"]["npmAuditTotal"] = res["total"]
        report_err["security"]["npmAuditPolicyRelevant"] = res["policyRelevant"]
        report_err["security"]["npmAuditError"] = res["error"]
        report_err["errors"]["npmAudit"] = [res["error"]]
        self.assertTrue(self.mod.evaluate_strict_failures(report_err))

        # 2. Legacy -1 sentinel without error string must ALSO fail closed
        report_neg = self._base_clean_report()
        report_neg["security"]["npmAuditTotal"] = -1
        report_neg["security"]["npmAuditPolicyRelevant"] = -1
        self.assertTrue(self.mod.evaluate_strict_failures(report_neg))

        # 3. Every severity (low, moderate, high, critical) must fail closed in --strict
        for sev in ("low", "moderate", "high", "critical"):
            with self.subTest(severity=sev):
                counts = {"info": 0, "low": 0, "moderate": 0, "high": 0, "critical": 0, "total": 1}
                counts[sev] = 1
                fake_proc = subprocess.CompletedProcess(
                    args=["npm", "audit", "--json"],
                    returncode=1,
                    stdout=json.dumps({"metadata": {"vulnerabilities": counts}}),
                    stderr="",
                )
                with mock.patch.object(self.mod.subprocess, "run", return_value=fake_proc):
                    audit = self.mod.run_npm_audit()
                self.assertIsNone(audit["error"])
                self.assertEqual(audit["policyRelevant"], 1)

                rep = self._base_clean_report()
                rep["security"].update(
                    {
                        "npmAuditTotal": audit["total"],
                        "npmAuditLow": audit["low"],
                        "npmAuditModerate": audit["moderate"],
                        "npmAuditHigh": audit["high"],
                        "npmAuditCritical": audit["critical"],
                        "npmAuditPolicyRelevant": audit["policyRelevant"],
                        "npmAuditHighOrCritical": audit["highOrCritical"],
                    }
                )
                failures = self.mod.evaluate_strict_failures(rep)
                self.assertTrue(failures, f"Severity '{sev}' must fail closed under --strict")


class TestRS078ReproducibleTarball(unittest.TestCase):
    def test_reproducible_tarball_identical_across_mtime_and_umask(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            out1 = root / "archive1.tar.gz"
            out2 = root / "archive2.tar.gz"

            def build_once(stage_name: str, out_file: Path, umask_val: str, mtime_val: int) -> None:
                stage = root / stage_name
                pkg = stage / "RapidSelect-0.3.1-linux-x86_64"
                pkg.mkdir(parents=True)
                make_executable(pkg / "rapidselect", "#!/usr/bin/env bash\necho ok\n")
                (pkg / "README.md").write_text("RapidSelect README\n", encoding="utf-8")
                (pkg / "LICENSE").write_text("AGPL-3.0-only\n", encoding="utf-8")
                os.utime(pkg / "rapidselect", (mtime_val, mtime_val))
                os.utime(pkg / "README.md", (mtime_val, mtime_val))
                os.utime(pkg / "LICENSE", (mtime_val, mtime_val))

                res = run_bash(
                    f'umask {umask_val}; source "{RELEASE_COMMON}"; '
                    f'rs_create_reproducible_tar_gz "{stage}" "RapidSelect-0.3.1-linux-x86_64" "{out_file}"',
                    env={"SOURCE_DATE_EPOCH": "1712345678"},
                )
                self.assertEqual(res.returncode, 0, res.stderr)

            build_once("stage1", out1, "0022", 1700000001)
            build_once("stage2", out2, "0077", 1750000099)

            self.assertEqual(sha256_file(out1), sha256_file(out2))

            # Verify gzip header MTIME is zeroed (-n)
            raw_gz = out1.read_bytes()
            gzip_mtime = struct.unpack("<I", raw_gz[4:8])[0]
            self.assertEqual(gzip_mtime, 0)

            # Verify tar member metadata (uid=0, gid=0, deterministic mtime, normalized modes)
            with tarfile.open(fileobj=io.BytesIO(gzip.decompress(raw_gz)), mode="r:") as tf:
                members = {m.name: m for m in tf.getmembers()}
                self.assertIn("RapidSelect-0.3.1-linux-x86_64/rapidselect", members)
                for m in members.values():
                    self.assertEqual(m.uid, 0)
                    self.assertEqual(m.gid, 0)
                    self.assertEqual(m.mtime, 1712345678)
                self.assertEqual(members["RapidSelect-0.3.1-linux-x86_64"].mode, 0o755)
                self.assertEqual(members["RapidSelect-0.3.1-linux-x86_64/rapidselect"].mode, 0o755)
                self.assertEqual(members["RapidSelect-0.3.1-linux-x86_64/README.md"].mode, 0o644)


class TestRS086SequentialReleaseAndAuditMatrix(unittest.TestCase):
    def _copy_minimal_repo(self, dest: Path) -> Path:
        dest.mkdir(parents=True, exist_ok=True)
        shutil.copytree(REPO_ROOT / "scripts", dest / "scripts")
        for rel in (
            "package.json",
            "package-lock.json",
            "LICENSE",
            "README.md",
            "src-tauri/tauri.conf.json",
            "src-tauri/Cargo.toml",
            "packaging/rapidselect.desktop",
            "src-tauri/icons/icon.png",
        ):
            src = REPO_ROOT / rel
            dst = dest / rel
            dst.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(src, dst)
        return dest

    def _set_repo_version(self, repo: Path, version: str) -> None:
        pkg_path = repo / "package.json"
        pkg = json.loads(pkg_path.read_text(encoding="utf-8"))
        pkg["version"] = version
        pkg_path.write_text(json.dumps(pkg, indent=2) + "\n", encoding="utf-8")

        tauri_path = repo / "src-tauri" / "tauri.conf.json"
        tauri = json.loads(tauri_path.read_text(encoding="utf-8"))
        tauri["version"] = version
        tauri_path.write_text(json.dumps(tauri, indent=2) + "\n", encoding="utf-8")

        cargo_path = repo / "src-tauri" / "Cargo.toml"
        cargo_text = cargo_path.read_text(encoding="utf-8")
        updated_cargo, count = re.subn(
            r'^version\s*=\s*"[^"]+"',
            f'version = "{version}"',
            cargo_text,
            count=1,
            flags=re.MULTILINE,
        )
        self.assertEqual(count, 1, "Failed to update version in Cargo.toml")
        cargo_path.write_text(updated_cargo, encoding="utf-8")

    def _install_mock_linux_toolchain(self, tmp: Path, repo: Path) -> Path:
        bin_dir = tmp / "mock-bin"
        bin_dir.mkdir(parents=True, exist_ok=True)
        py_exe = sys.executable

        # Mock tauri CLI fixture reinstalled by mocked `npm ci`
        tauri_fixture = tmp / "mock-tauri-cli.sh"
        make_executable(
            tauri_fixture,
            f"""#!/usr/bin/env bash
set -euo pipefail
TARGET_TRIPLE=""
BUNDLES_CSV=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --target)
      TARGET_TRIPLE="$2"
      shift 2
      ;;
    --bundles)
      BUNDLES_CSV="$2"
      shift 2
      ;;
    --)
      break
      ;;
    *)
      shift
      ;;
  esac
done

VERSION="$("{py_exe}" -c 'import json; print(json.load(open("package.json", encoding="utf-8"))["version"])')"
if [ -n "$TARGET_TRIPLE" ]; then
  REL_DIR="src-tauri/target/${{TARGET_TRIPLE}}/release"
  ARCH="${{TARGET_TRIPLE%%-*}}"
else
  REL_DIR="src-tauri/target/release"
  ARCH="$(uname -m)"
fi
BUNDLE_DIR="${{REL_DIR}}/bundle"

# Verify build-release-linux.sh cleaned stale bundle artifacts before running Tauri.
if find "${{BUNDLE_DIR}}" -type f 2>/dev/null | grep -q "0\\.2\\.0"; then
  echo "ERROR: stale 0.2.0 bundle artifact was not cleaned before tauri build" >&2
  exit 99
fi

mkdir -p "${{REL_DIR}}" "${{BUNDLE_DIR}}/deb" "${{BUNDLE_DIR}}/rpm" "${{BUNDLE_DIR}}/appimage"
cat > "${{REL_DIR}}/rapidselect" <<EOF
#!/usr/bin/env bash
echo "RapidSelect ${{VERSION}} (${{ARCH}})"
EOF
chmod 0755 "${{REL_DIR}}/rapidselect"

case "$ARCH" in
  x86_64)
    DEB_ARCH="amd64"
    RPM_ARCH="x86_64"
    APP_ARCH="amd64"
    ;;
  aarch64)
    DEB_ARCH="arm64"
    RPM_ARCH="aarch64"
    APP_ARCH="aarch64"
    ;;
  *)
    DEB_ARCH="$ARCH"
    RPM_ARCH="$ARCH"
    APP_ARCH="$ARCH"
    ;;
esac

# Always emit all three bundle types on disk to prove build-release-linux.sh strictly
# stages ONLY the bundle types requested via --bundles.
printf 'deb-payload-%s-%s\\n' "$VERSION" "$ARCH" > "${{BUNDLE_DIR}}/deb/RapidSelect_${{VERSION}}_${{DEB_ARCH}}.deb"
printf 'rpm-payload-%s-%s\\n' "$VERSION" "$ARCH" > "${{BUNDLE_DIR}}/rpm/RapidSelect-${{VERSION}}-1.${{RPM_ARCH}}.rpm"
printf 'appimage-payload-%s-%s\\n' "$VERSION" "$ARCH" > "${{BUNDLE_DIR}}/appimage/RapidSelect_${{VERSION}}_${{APP_ARCH}}.AppImage"
""",
        )

        make_executable(
            bin_dir / "node",
            f"""#!/usr/bin/env bash
set -euo pipefail
if [ "${{1:-}}" = "-v" ]; then
  echo "v22.20.0"
  exit 0
fi
if [ "${{1:-}}" = "-e" ] && [ -n "${{3:-}}" ]; then
  "{py_exe}" -c 'import json, sys; print(json.load(open(sys.argv[1], encoding="utf-8"))["version"])' "$3"
  exit 0
fi
exit 1
""",
        )
        make_executable(
            bin_dir / "npm",
            f"""#!/usr/bin/env bash
set -euo pipefail
if [ "${{1:-}}" = "ci" ]; then
  mkdir -p node_modules/.bin
  printf '{{"packages":{{}}}}\\n' > node_modules/.package-lock.json
  cp "{tauri_fixture}" node_modules/.bin/tauri
  chmod 0755 node_modules/.bin/tauri
  exit 0
fi
exit 0
""",
        )
        make_executable(bin_dir / "cargo", "#!/usr/bin/env bash\nexit 0\n")
        make_executable(
            bin_dir / "rustc",
            "#!/usr/bin/env bash\necho 'rustc 1.95.0 (mock1234 2026-01-01)'\n",
        )
        make_executable(bin_dir / "pkg-config", "#!/usr/bin/env bash\nexit 0\n")

        # Also seed node_modules/.bin/tauri initially so the layout matches a prepared repo
        nm_bin = repo / "node_modules" / ".bin"
        nm_bin.mkdir(parents=True, exist_ok=True)
        shutil.copy2(tauri_fixture, nm_bin / "tauri")
        return bin_dir

    @unittest.skipUnless(sys.platform.startswith("linux"), "Linux release build smoke test requires Linux")
    def test_two_sequential_linux_releases_multi_version_and_multi_arch_isolation(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = self._copy_minimal_repo(tmp / "repo")
            bin_dir = self._install_mock_linux_toolchain(tmp, repo)
            build_script = repo / "scripts" / "build-release-linux.sh"

            base_env = os.environ.copy()
            base_env.pop("RS_ROOT_DIR", None)
            base_env["PATH"] = f"{bin_dir}:{os.environ['PATH']}"
            base_env["SOURCE_DATE_EPOCH"] = "1712345678"

            # --- Build 1: v0.3.0 / x86_64 / --bundles deb ---
            self._set_repo_version(repo, "0.3.0")
            stale_x86_bundle = repo / "src-tauri" / "target" / "x86_64-unknown-linux-gnu" / "release" / "bundle"
            (stale_x86_bundle / "deb").mkdir(parents=True, exist_ok=True)
            (stale_x86_bundle / "rpm").mkdir(parents=True, exist_ok=True)
            (stale_x86_bundle / "deb" / "RapidSelect_0.2.0_amd64.deb").write_bytes(b"stale-0.2.0-deb")
            (stale_x86_bundle / "rpm" / "RapidSelect-0.2.0-1.x86_64.rpm").write_bytes(b"stale-0.2.0-rpm")

            res1 = subprocess.run(
                [
                    "bash",
                    str(build_script),
                    "--target",
                    "x86_64-unknown-linux-gnu",
                    "--bundles",
                    "deb",
                    "--skip-checks",
                    "--no-install",
                ],
                capture_output=True,
                text=True,
                env=base_env,
                cwd=str(repo),
            )
            self.assertEqual(res1.returncode, 0, f"Build 1 failed:\nSTDOUT:\n{res1.stdout}\nSTDERR:\n{res1.stderr}")

            out_v030 = repo / "release-artifacts" / "v0.3.0" / "linux" / "x86_64"
            expected_v030 = sorted(
                [
                    "RapidSelect_0.3.0_amd64.deb",
                    "RapidSelect_0.3.0_linux_x86_64.tar.gz",
                    "SHA256SUMS-linux-x86_64.txt",
                ]
            )
            actual_v030 = sorted(p.name for p in out_v030.iterdir())
            self.assertEqual(actual_v030, expected_v030)
            self.assertFalse(any("0.2.0" in name for name in actual_v030))
            self.assertFalse(any(name.endswith(".rpm") for name in actual_v030))

            v030_snapshot = {p.name: sha256_file(p) for p in out_v030.iterdir()}

            # --- Build 2: upgrade same repo to v0.3.1 / aarch64 / --bundles rpm,appimage ---
            self._set_repo_version(repo, "0.3.1")
            # Pre-seed stale 0.3.0 deb in aarch64 bundle/deb as well (while x86_64 0.3.0 deb also remains)
            stale_arm_deb = repo / "src-tauri" / "target" / "aarch64-unknown-linux-gnu" / "release" / "bundle" / "deb"
            stale_arm_deb.mkdir(parents=True, exist_ok=True)
            (stale_arm_deb / "RapidSelect_0.3.0_arm64.deb").write_bytes(b"stale-0.3.0-arm-deb")

            res2 = subprocess.run(
                [
                    "bash",
                    str(build_script),
                    "--target",
                    "aarch64-unknown-linux-gnu",
                    "--bundles",
                    "rpm,appimage",
                    "--skip-checks",
                    "--no-install",
                ],
                capture_output=True,
                text=True,
                env=base_env,
                cwd=str(repo),
            )
            self.assertEqual(res2.returncode, 0, f"Build 2 failed:\nSTDOUT:\n{res2.stdout}\nSTDERR:\n{res2.stderr}")

            out_v031 = repo / "release-artifacts" / "v0.3.1" / "linux" / "aarch64"
            expected_v031 = sorted(
                [
                    "RapidSelect-0.3.1-1.aarch64.rpm",
                    "RapidSelect_0.3.1_aarch64.AppImage",
                    "RapidSelect_0.3.1_linux_aarch64.tar.gz",
                    "SHA256SUMS-linux-aarch64.txt",
                ]
            )
            actual_v031 = sorted(p.name for p in out_v031.iterdir())
            self.assertEqual(actual_v031, expected_v031)
            self.assertFalse(any("0.3.0" in name for name in actual_v031))
            self.assertFalse(any(name.endswith(".deb") for name in actual_v031))

            # Verify Build 1 output directory is completely untouched after Build 2
            self.assertEqual(sorted(p.name for p in out_v030.iterdir()), expected_v030)
            self.assertEqual({p.name: sha256_file(p) for p in out_v030.iterdir()}, v030_snapshot)

            # Verify `sha256sum -c` passes cleanly in BOTH output directories
            for out_dir, sums_name in (
                (out_v030, "SHA256SUMS-linux-x86_64.txt"),
                (out_v031, "SHA256SUMS-linux-aarch64.txt"),
            ):
                chk = subprocess.run(
                    ["sha256sum", "-c", sums_name],
                    capture_output=True,
                    text=True,
                    cwd=str(out_dir),
                )
                self.assertEqual(chk.returncode, 0, f"sha256sum -c failed in {out_dir}:\n{chk.stderr}")

    def _build_restricted_audit_bin(
        self,
        bin_dir: Path,
        *,
        npm_rc: int = 0,
        cargo_audit_rc: int = 0,
        include_cargo_audit: bool = True,
        include_python3: bool = True,
    ) -> None:
        bin_dir.mkdir(parents=True, exist_ok=True)
        for tool in ("bash", "dirname", "pwd"):
            src = shutil.which(tool)
            assert src is not None, f"Missing POSIX utility {tool}"
            os.symlink(src, bin_dir / tool)
        if include_python3:
            py_src = shutil.which("python3") or sys.executable
            os.symlink(py_src, bin_dir / "python3")

        make_executable(bin_dir / "npm", f"#!/usr/bin/env bash\nexit {npm_rc}\n")
        if include_cargo_audit:
            make_executable(bin_dir / "cargo-audit", "#!/usr/bin/env bash\nexit 0\n")
            make_executable(bin_dir / "cargo", f"#!/usr/bin/env bash\nexit {cargo_audit_rc}\n")
        else:
            make_executable(bin_dir / "cargo", "#!/usr/bin/env bash\nexit 0\n")

    def test_audit_deps_fail_closed_matrix(self) -> None:
        cases = [
            ("all_clean", 0, 0, True, True, 0, 0, ""),
            ("npm_audit_fails", 1, 0, True, True, 0, 1, ""),
            ("cargo_audit_fails", 0, 1, True, True, 0, 1, ""),
            ("check_deps_strict_fails", 0, 0, True, True, 1, 1, "mocked yank/network failure"),
            ("missing_python3", 0, 0, True, False, 0, 1, "python3 is not installed"),
            ("missing_cargo_audit", 0, 0, False, True, 0, 1, "cargo-audit is not installed"),
        ]

        for (
            label,
            npm_rc,
            cargo_rc,
            has_cargo_audit,
            has_python3,
            check_deps_rc,
            expected_rc,
            expected_err,
        ) in cases:
            with self.subTest(case=label), tempfile.TemporaryDirectory() as td:
                tmp = Path(td)
                repo = tmp / "repo"
                (repo / "scripts").mkdir(parents=True)
                shutil.copy2(AUDIT_DEPS, repo / "scripts" / "audit-deps.sh")
                make_executable(
                    repo / "scripts" / "check-deps.py",
                    f"""#!/usr/bin/env python3
import sys
if "--strict" not in sys.argv:
    sys.stderr.write("missing --strict flag\\n")
    sys.exit(2)
if {check_deps_rc} != 0:
    sys.stderr.write("mocked yank/network failure\\n")
sys.exit({check_deps_rc})
""",
                )

                bin_dir = tmp / "bin"
                self._build_restricted_audit_bin(
                    bin_dir,
                    npm_rc=npm_rc,
                    cargo_audit_rc=cargo_rc,
                    include_cargo_audit=has_cargo_audit,
                    include_python3=has_python3,
                )

                env = {
                    "PATH": str(bin_dir),
                    "RS_ROOT_DIR": str(repo),
                }
                res = subprocess.run(
                    ["bash", str(repo / "scripts" / "audit-deps.sh")],
                    capture_output=True,
                    text=True,
                    env=env,
                )
                if expected_rc == 0:
                    self.assertEqual(res.returncode, 0, f"{label} unexpectedly failed: {res.stderr}")
                else:
                    self.assertNotEqual(res.returncode, 0, f"{label} must fail closed")
                    if expected_err:
                        self.assertIn(expected_err, res.stderr)

    def test_audit_deps_propagates_real_check_deps_strict_parse_failure(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            repo = self._copy_minimal_repo(tmp / "repo")
            # Corrupt package.json so real check-deps.py --strict fails closed immediately offline.
            (repo / "package.json").write_text("{corrupt-json\n", encoding="utf-8")

            bin_dir = tmp / "bin"
            self._build_restricted_audit_bin(
                bin_dir,
                npm_rc=0,
                cargo_audit_rc=0,
                include_cargo_audit=True,
                include_python3=True,
            )

            env = {
                "PATH": str(bin_dir),
                "RS_ROOT_DIR": str(repo),
            }
            res = subprocess.run(
                ["bash", str(repo / "scripts" / "audit-deps.sh")],
                capture_output=True,
                text=True,
                env=env,
            )
            self.assertNotEqual(res.returncode, 0, "Real check-deps.py --strict parse failure must fail closed")


if __name__ == "__main__":
    unittest.main(verbosity=2)
