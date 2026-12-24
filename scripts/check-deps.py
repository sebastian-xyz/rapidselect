#!/usr/bin/env python3
"""RapidSelect dependency & update policy checker (npm + Cargo).

Checks all project dependency rules using Python 3 stdlib only:
  1. 14-day release cooldown (configurable via --cooldown-days)
  2. Eligible compatible updates vs. major updates vs. cooling-down releases
  3. Tauri Rust <-> JS major.minor version parity
  4. Yanked crates in src-tauri/Cargo.lock & deprecated npm packages
  5. Live security advisories via OSV.dev (npm + crates.io) & npm audit
     (security fixes are explicitly highlighted as exempt from the cooldown)
"""

from __future__ import annotations

import argparse
import concurrent.futures
import datetime as dt
import json
import os
import re
import subprocess
import sys
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Any

USER_AGENT = "rapidselect-check-deps/1.0 (https://github.com/sebastian-xyz/rapidselect)"
SEMVER_RE = re.compile(r"^(\d+)\.(\d+)\.(\d+)$")
SKIP_NPM_PLATFORM_PREFIXES = (
    "@esbuild/",
    "@rollup/rollup-",
    "@tailwindcss/oxide-",
    "lightningcss-",
    "@tauri-apps/cli-",
)


class Color:
    def __init__(self, enabled: bool) -> None:
        self.enabled = enabled

    def _wrap(self, code: str, text: str) -> str:
        return f"\033[{code}m{text}\033[0m" if self.enabled else text

    def bold(self, s: str) -> str:
        return self._wrap("1", s)

    def dim(self, s: str) -> str:
        return self._wrap("2", s)

    def red(self, s: str) -> str:
        return self._wrap("31", s)

    def green(self, s: str) -> str:
        return self._wrap("32", s)

    def yellow(self, s: str) -> str:
        return self._wrap("33", s)

    def cyan(self, s: str) -> str:
        return self._wrap("36", s)


def parse_semver(ver: str) -> tuple[int, int, int] | None:
    m = SEMVER_RE.match(ver.strip())
    if not m:
        return None
    return (int(m.group(1)), int(m.group(2)), int(m.group(3)))


def is_compatible_upgrade(
    cur: tuple[int, int, int], cand: tuple[int, int, int], cargo_semver: bool
) -> bool:
    if cand <= cur:
        return False
    if cargo_semver and cur[0] == 0:
        # In Cargo SemVer, 0.x -> 0.(x+1) is breaking; 0.0.x -> 0.0.(x+1) is breaking.
        if cur[1] == 0:
            return False
        return cand[0] == 0 and cand[1] == cur[1]
    return cand[0] == cur[0]


def parse_iso_utc(raw: str) -> dt.datetime | None:
    if not raw:
        return None
    try:
        parsed = dt.datetime.fromisoformat(raw.replace("Z", "+00:00"))
        if parsed.tzinfo is None:
            parsed = parsed.replace(tzinfo=dt.timezone.utc)
        return parsed.astimezone(dt.timezone.utc)
    except ValueError:
        return None


def http_json(url: str, body: dict[str, Any] | None = None, timeout: int = 20) -> Any:
    headers = {"User-Agent": USER_AGENT, "Accept": "application/json"}
    data = None
    if body is not None:
        data = json.dumps(body).encode("utf-8")
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(url, data=data, headers=headers)
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        return json.loads(resp.read().decode("utf-8"))


def sparse_crates_path(name: str) -> str:
    n = name.lower()
    if len(n) == 1:
        return f"1/{n}"
    if len(n) == 2:
        return f"2/{n}"
    if len(n) == 3:
        return f"3/{n[0]}/{n}"
    return f"{n[:2]}/{n[2:4]}/{n}"


def load_direct_cargo_deps(cargo_toml_path: Path) -> dict[str, str]:
    raw = cargo_toml_path.read_text(encoding="utf-8")
    deps: dict[str, str] = {}
    try:
        import tomllib  # Python 3.11+

        parsed = tomllib.loads(raw)
        for section in ("dependencies", "build-dependencies", "dev-dependencies"):
            for name, spec in parsed.get(section, {}).items():
                ver = spec if isinstance(spec, str) else spec.get("version", "*")
                deps[name] = str(ver)
        return deps
    except Exception:
        # Fallback parser for Python < 3.11
        section = ""
        for line in raw.splitlines():
            stripped = line.strip()
            if stripped.startswith("[") and stripped.endswith("]"):
                section = stripped[1:-1].strip()
                continue
            if section in ("dependencies", "build-dependencies", "dev-dependencies"):
                m = re.match(r'^([A-Za-z0-9_-]+)\s*=\s*(.+)$', stripped)
                if m:
                    name, rest = m.group(1), m.group(2)
                    vm = re.search(r'version\s*=\s*"([^"]+)"|^"([^"]+)"', rest)
                    deps[name] = (vm.group(1) or vm.group(2)) if vm else "*"
        return deps


def load_cargo_lock(cargo_lock_path: Path) -> list[tuple[str, str]]:
    txt = cargo_lock_path.read_text(encoding="utf-8")
    pkgs: list[tuple[str, str]] = []
    for block in txt.split("[[package]]")[1:]:
        m_name = re.search(r'^name = "([^"]+)"', block, re.M)
        m_ver = re.search(r'^version = "([^"]+)"', block, re.M)
        m_src = re.search(r'^source = "([^"]+)"', block, re.M)
        if m_name and m_ver and m_src and "crates.io" in m_src.group(1):
            pkgs.append((m_name.group(1), m_ver.group(1)))
    return pkgs


def load_npm_lock(lock_path: Path) -> tuple[dict[str, str], list[tuple[str, str]], list[tuple[str, str, str]]]:
    lock = json.loads(lock_path.read_text(encoding="utf-8"))
    top_level: dict[str, str] = {}
    all_pkgs: set[tuple[str, str]] = set()
    deprecated: list[tuple[str, str, str]] = []

    for path, info in lock.get("packages", {}).items():
        if not path or "version" not in info:
            continue
        ver = str(info["version"])
        name = path.split("node_modules/")[-1]
        all_pkgs.add((name, ver))
        if path == f"node_modules/{name}":
            top_level[name] = ver
        if info.get("deprecated"):
            deprecated.append((name, ver, str(info["deprecated"])))

    return top_level, sorted(all_pkgs), sorted(set(deprecated))


def fetch_npm_times(name: str) -> tuple[dict[str, str], str | None]:
    encoded = urllib.parse.quote(name, safe="")
    http_err: str | None = None
    try:
        data = http_json(f"https://registry.npmjs.org/{encoded}", timeout=20)
        if isinstance(data, dict) and isinstance(data.get("time"), dict) and data["time"]:
            return data["time"], None
        http_err = "registry response missing non-empty 'time' object"
    except Exception as exc:
        http_err = str(exc)

    # Fallback to npm CLI if proxy/auth config is in ~/.npmrc
    try:
        out = subprocess.check_output(
            ["npm", "view", name, "time", "--json"],
            text=True,
            stderr=subprocess.PIPE,
            timeout=20,
        )
        parsed = json.loads(out)
        if isinstance(parsed, dict) and parsed:
            return parsed, None
        cli_err = "npm view returned non-dict or empty 'time' payload"
    except Exception as exc:
        cli_err = str(exc)

    return {}, f"npm registry lookup failed for {name}: {http_err}; npm fallback: {cli_err}"


def analyze_version_series(
    name: str,
    locked: str,
    versions_with_dates: list[tuple[str, dt.datetime, bool]],
    cutoff: dt.datetime,
    cooldown_days: int,
    cargo_semver: bool,
) -> dict[str, Any]:
    locked_sem = parse_semver(locked)
    locked_dt: dt.datetime | None = None
    locked_yanked = False

    stable: list[tuple[tuple[int, int, int], str, dt.datetime]] = []
    for ver, published, yanked in versions_with_dates:
        if ver == locked:
            locked_dt = published
            locked_yanked = yanked
        if yanked:
            continue
        sem = parse_semver(ver)
        if sem is None:
            continue
        stable.append((sem, ver, published))

    eligible_compat = None
    eligible_major = None
    cooling_compat = None
    cooling_major = None
    latest_overall = None

    if stable:
        stable.sort(key=lambda item: item[0])
        latest_overall = stable[-1]

    if locked_sem is not None:
        compat_eligible = [
            item
            for item in stable
            if is_compatible_upgrade(locked_sem, item[0], cargo_semver) and item[2] <= cutoff
        ]
        if compat_eligible:
            eligible_compat = compat_eligible[-1]

        major_eligible = [
            item
            for item in stable
            if item[0] > locked_sem
            and not is_compatible_upgrade(locked_sem, item[0], cargo_semver)
            and item[2] <= cutoff
        ]
        if major_eligible:
            eligible_major = major_eligible[-1]

        compat_cooling = [
            item
            for item in stable
            if is_compatible_upgrade(locked_sem, item[0], cargo_semver) and item[2] > cutoff
        ]
        if compat_cooling:
            cooling_compat = compat_cooling[-1]

        major_cooling = [
            item
            for item in stable
            if item[0] > locked_sem
            and not is_compatible_upgrade(locked_sem, item[0], cargo_semver)
            and item[2] > cutoff
        ]
        if major_cooling:
            cooling_major = major_cooling[-1]

    too_new = bool(locked_dt is not None and locked_dt > cutoff)

    def fmt_item(item: tuple[tuple[int, int, int], str, dt.datetime] | None) -> dict[str, str] | None:
        if item is None:
            return None
        ready_date = (item[2] + dt.timedelta(days=cooldown_days)).strftime("%Y-%m-%d")
        return {
            "version": item[1],
            "published": item[2].strftime("%Y-%m-%d"),
            "readyOn": ready_date,
        }

    return {
        "name": name,
        "locked": locked,
        "lockedPublished": locked_dt.strftime("%Y-%m-%d") if locked_dt else "?",
        "lockedTooNew": too_new,
        "lockedYanked": locked_yanked,
        "eligibleCompat": fmt_item(eligible_compat),
        "eligibleMajor": fmt_item(eligible_major),
        "coolingCompat": fmt_item(cooling_compat),
        "coolingMajor": fmt_item(cooling_major),
        "latest": fmt_item(latest_overall),
    }


def check_npm_direct(
    direct_names: list[str],
    top_locked: dict[str, str],
    cutoff: dt.datetime,
    cooldown_days: int,
) -> tuple[list[dict[str, Any]], list[str]]:
    def worker(name: str) -> tuple[dict[str, Any], str | None]:
        locked = top_locked.get(name, "?")
        times, err = fetch_npm_times(name)
        entries: list[tuple[str, dt.datetime, bool]] = []
        for ver, ts in times.items():
            if ver in ("created", "modified"):
                continue
            parsed = parse_iso_utc(ts)
            if parsed is not None:
                entries.append((ver, parsed, False))
        row = analyze_version_series(
            name, locked, entries, cutoff, cooldown_days, cargo_semver=False
        )
        if err:
            row["fetchError"] = err
        return row, err

    results: list[dict[str, Any]] = []
    errors: list[str] = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=12) as pool:
        for row, err in pool.map(worker, direct_names):
            results.append(row)
            if err:
                errors.append(err)
    return sorted(results, key=lambda r: r["name"]), sorted(errors)


def check_npm_transitive_age(
    all_npm: list[tuple[str, str]], direct_names: set[str], cutoff: dt.datetime
) -> tuple[list[dict[str, str]], list[str]]:
    targets = [
        (n, v)
        for n, v in all_npm
        if n not in direct_names
        and not any(n.startswith(p) for p in SKIP_NPM_PLATFORM_PREFIXES)
    ]

    def worker(item: tuple[str, str]) -> tuple[dict[str, str] | None, str | None]:
        name, ver = item
        times, err = fetch_npm_times(name)
        if err:
            return None, err
        ts = times.get(ver)
        parsed = parse_iso_utc(ts) if ts else None
        if parsed and parsed > cutoff:
            return {"name": name, "version": ver, "published": parsed.strftime("%Y-%m-%d")}, None
        return None, None

    hits: list[dict[str, str]] = []
    errors: list[str] = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=12) as pool:
        for hit, err in pool.map(worker, targets):
            if hit is not None:
                hits.append(hit)
            if err is not None:
                errors.append(err)
    return sorted(hits, key=lambda x: (x["name"], x["version"])), sorted(set(errors))


def select_locked_for_spec(locked_vers: list[str], spec: str) -> str:
    """Picks the Cargo.lock version matching the Cargo.toml requirement's SemVer compatibility."""
    if not locked_vers:
        return "?"
    m = re.search(r"(\d+)(?:\.(\d+))?(?:\.(\d+))?", spec)
    if m:
        req_maj = int(m.group(1))
        req_min = int(m.group(2)) if m.group(2) is not None else None
        matching = []
        for v in locked_vers:
            sem = parse_semver(v)
            if not sem:
                continue
            if req_maj == 0 and req_min is not None:
                if sem[0] == 0 and sem[1] == req_min:
                    matching.append((sem, v))
            elif sem[0] == req_maj:
                matching.append((sem, v))
        if matching:
            matching.sort(key=lambda x: x[0])
            return matching[-1][1]
    return sorted(locked_vers, key=lambda v: parse_semver(v) or (0, 0, 0))[-1]


def check_cargo_direct(
    direct_deps: dict[str, str],
    cargo_lock: list[tuple[str, str]],
    cutoff: dt.datetime,
    cooldown_days: int,
) -> tuple[list[dict[str, Any]], list[str]]:
    lock_map: dict[str, list[str]] = {}
    for n, v in cargo_lock:
        lock_map.setdefault(n, []).append(v)

    def worker(item: tuple[str, str]) -> tuple[dict[str, Any], str | None]:
        name, spec = item
        locked = select_locked_for_spec(lock_map.get(name, []), spec)
        entries: list[tuple[str, dt.datetime, bool]] = []
        err: str | None = None
        try:
            info = http_json(f"https://crates.io/api/v1/crates/{name}", timeout=20)
            if not isinstance(info, dict) or not isinstance(info.get("versions"), list):
                err = f"crates.io lookup failed for {name}: response missing 'versions' list"
            else:
                for vo in info["versions"]:
                    if not isinstance(vo, dict) or "num" not in vo:
                        continue
                    parsed = parse_iso_utc(vo.get("created_at", ""))
                    if parsed is not None:
                        entries.append((str(vo["num"]), parsed, bool(vo.get("yanked", False))))
        except Exception as exc:
            err = f"crates.io lookup failed for {name}: {exc}"
        row = analyze_version_series(
            name, locked, entries, cutoff, cooldown_days, cargo_semver=True
        )
        if err:
            row["fetchError"] = err
        return row, err

    results: list[dict[str, Any]] = []
    errors: list[str] = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=8) as pool:
        for row, err in pool.map(worker, sorted(direct_deps.items())):
            results.append(row)
            if err:
                errors.append(err)
    return sorted(results, key=lambda r: r["name"]), sorted(errors)


def check_cargo_yanks(cargo_lock: list[tuple[str, str]]) -> tuple[list[dict[str, str]], list[str]]:
    by_name: dict[str, list[str]] = {}
    for n, v in cargo_lock:
        by_name.setdefault(n, []).append(v)

    def worker(item: tuple[str, list[str]]) -> tuple[list[dict[str, str]], list[str]]:
        name, vers = item
        url = f"https://index.crates.io/{sparse_crates_path(name)}"
        yanked_hits: list[dict[str, str]] = []
        errs: list[str] = []
        try:
            req = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
            with urllib.request.urlopen(req, timeout=15) as resp:
                lines = resp.read().decode("utf-8").splitlines()
            status_map: dict[str, bool] = {}
            for line in lines:
                if not line.strip():
                    continue
                obj = json.loads(line)
                v = obj.get("vers")
                if v in vers:
                    status_map[v] = bool(obj.get("yanked", False))
            for v in vers:
                if v not in status_map:
                    errs.append(f"{name}@{v}: version missing from crates.io sparse index")
                elif status_map[v]:
                    yanked_hits.append({"name": name, "version": v})
        except Exception as exc:
            errs.append(f"{name}: {exc}")
        return yanked_hits, errs

    all_yanked: list[dict[str, str]] = []
    all_errs: list[str] = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=20) as pool:
        for yh, errs in pool.map(worker, by_name.items()):
            all_yanked.extend(yh)
            all_errs.extend(errs)
    all_yanked.sort(key=lambda x: (x["name"], x["version"]))
    all_errs.sort()
    return all_yanked, all_errs


def query_osv(ecosystem: str, pkgs: list[tuple[str, str]]) -> tuple[list[dict[str, Any]], list[str]]:
    hits: list[tuple[str, str, str]] = []
    errors: list[str] = []
    for i in range(0, len(pkgs), 200):
        chunk = pkgs[i : i + 200]
        queries = [
            {"package": {"name": n, "ecosystem": ecosystem}, "version": v} for n, v in chunk
        ]
        try:
            resp = http_json("https://api.osv.dev/v1/querybatch", body={"queries": queries}, timeout=25)
        except Exception as exc:
            errors.append(f"OSV querybatch failed for {ecosystem} (batch {i // 200 + 1}): {exc}")
            continue
        if not isinstance(resp, dict) or not isinstance(resp.get("results"), list):
            errors.append(f"OSV querybatch returned invalid payload for {ecosystem} (batch {i // 200 + 1})")
            continue
        results = resp["results"]
        if len(results) != len(chunk):
            errors.append(
                f"OSV querybatch result count mismatch for {ecosystem} "
                f"(expected {len(chunk)}, got {len(results)})"
            )
            continue
        for (n, v), res in zip(chunk, results):
            if not isinstance(res, dict):
                errors.append(f"OSV querybatch returned non-object result for {ecosystem} {n}@{v}")
                continue
            for vuln in res.get("vulns", []):
                if not isinstance(vuln, dict):
                    continue
                vid = vuln.get("id")
                if vid:
                    hits.append((n, v, str(vid)))

    # Fetch full advisory details for each hit
    unique_ids = sorted({vid for _, _, vid in hits})
    details: dict[str, dict[str, Any]] = {}

    def fetch_detail(vid: str) -> tuple[str, dict[str, Any], str | None]:
        try:
            det = http_json(f"https://api.osv.dev/v1/vulns/{vid}", timeout=15)
            if not isinstance(det, dict):
                return vid, {}, f"OSV detail lookup returned non-object payload for {vid}"
            return vid, det, None
        except Exception as exc:
            return vid, {}, f"OSV detail lookup failed for {vid}: {exc}"

    with concurrent.futures.ThreadPoolExecutor(max_workers=10) as pool:
        for vid, det, err in pool.map(fetch_detail, unique_ids):
            details[vid] = det
            if err:
                errors.append(err)

    out: list[dict[str, Any]] = []
    for name, ver, vid in sorted(set(hits)):
        det = details.get(vid, {})
        summary = str(det.get("summary") or (det.get("details", "").splitlines()[0] if det.get("details") else ""))
        published = str(det.get("published", ""))[:10]
        fixed_versions: list[str] = []
        for aff in det.get("affected", []):
            pkg = aff.get("package", {})
            if pkg.get("name") == name and pkg.get("ecosystem") == ecosystem:
                for rng in aff.get("ranges", []):
                    for ev in rng.get("events", []):
                        if "fixed" in ev:
                            fixed_versions.append(str(ev["fixed"]))
        raw_severity = ""
        db_spec = det.get("database_specific")
        if isinstance(db_spec, dict) and db_spec.get("severity"):
            raw_severity = str(db_spec["severity"]).lower()
        is_unmaintained = ("unmaintained" in summary.lower()) and (
            raw_severity not in ("low", "moderate", "medium", "high", "critical")
        )
        out.append(
            {
                "ecosystem": ecosystem,
                "name": name,
                "version": ver,
                "id": vid,
                "published": published,
                "severity": raw_severity or "unspecified",
                "summary": summary,
                "fixed": sorted(set(fixed_versions)),
                "informational": is_unmaintained,
            }
        )
    return out, sorted(errors)


def check_tauri_parity(
    top_npm: dict[str, str], cargo_lock: list[tuple[str, str]]
) -> list[dict[str, str]]:
    cargo_map = {n: v for n, v in cargo_lock}
    pairs = [
        ("tauri", "@tauri-apps/api"),
        ("tauri", "@tauri-apps/cli"),
        ("tauri-plugin-dialog", "@tauri-apps/plugin-dialog"),
    ]
    mismatches: list[dict[str, str]] = []
    for crate, npm_pkg in pairs:
        cv = cargo_map.get(crate)
        nv = top_npm.get(npm_pkg)
        if not cv or not nv:
            continue
        cs = parse_semver(cv)
        ns = parse_semver(nv)
        if cs and ns and (cs[0], cs[1]) != (ns[0], ns[1]):
            mismatches.append(
                {"crate": crate, "crateVersion": cv, "npm": npm_pkg, "npmVersion": nv}
            )
    return mismatches


def run_npm_audit() -> dict[str, Any]:
    def fail_result(reason: str) -> dict[str, Any]:
        return {
            "total": -1,
            "low": -1,
            "moderate": -1,
            "high": -1,
            "critical": -1,
            "info": -1,
            "policyRelevant": -1,
            "highOrCritical": -1,
            "error": reason,
        }

    try:
        proc = subprocess.run(
            ["npm", "audit", "--json"],
            capture_output=True,
            text=True,
            timeout=30,
        )
        raw_out = proc.stdout.strip()
        if not raw_out:
            stderr_msg = proc.stderr.strip()
            detail = f": {stderr_msg}" if stderr_msg else ""
            return fail_result(f"npm audit produced empty output (exit code {proc.returncode}){detail}")

        data = json.loads(raw_out)
        if not isinstance(data, dict):
            return fail_result("npm audit returned non-object JSON payload")

        if data.get("error"):
            err_obj = data["error"]
            if isinstance(err_obj, dict):
                summary = err_obj.get("summary") or err_obj.get("code") or str(err_obj)
            else:
                summary = str(err_obj)
            return fail_result(f"npm audit error: {summary}")

        meta = data.get("metadata")
        vulns = meta.get("vulnerabilities") if isinstance(meta, dict) else None
        if not isinstance(vulns, dict):
            return fail_result(
                f"npm audit JSON missing metadata.vulnerabilities (exit code {proc.returncode})"
            )

        low = int(vulns.get("low", 0))
        moderate = int(vulns.get("moderate", 0))
        high = int(vulns.get("high", 0))
        critical = int(vulns.get("critical", 0))
        info = int(vulns.get("info", 0))
        policy_relevant = low + moderate + high + critical
        total = int(vulns.get("total", policy_relevant + info))
        high_crit = high + critical

        if proc.returncode != 0 and total == 0 and policy_relevant == 0:
            return fail_result(
                f"npm audit exited with code {proc.returncode} without vulnerability details"
            )

        return {
            "total": total,
            "low": low,
            "moderate": moderate,
            "high": high,
            "critical": critical,
            "info": info,
            "policyRelevant": policy_relevant,
            "highOrCritical": high_crit,
            "error": None,
        }
    except Exception as exc:
        return fail_result(f"npm audit execution failed: {exc}")


def evaluate_strict_failures(report: dict[str, Any]) -> list[str]:
    """Return a list of all fail-closed policy/error reasons for --strict mode."""
    failures: list[str] = []

    errors = report.get("errors", {})
    if isinstance(errors, dict):
        for category, items in errors.items():
            if isinstance(items, list) and items:
                failures.append(f"{category}: {len(items)} check error(s) (e.g. {items[0]})")
            elif isinstance(items, str) and items:
                failures.append(f"{category}: {items}")

    sec = report.get("security", {})
    npm_err = sec.get("npmAuditError")
    npm_total = int(sec.get("npmAuditTotal", 0))
    npm_low = int(sec.get("npmAuditLow", 0))
    npm_mod = int(sec.get("npmAuditModerate", 0))
    npm_high = int(sec.get("npmAuditHigh", 0))
    npm_crit = int(sec.get("npmAuditCritical", 0))
    npm_policy = int(
        sec.get(
            "npmAuditPolicyRelevant",
            -1 if npm_total < 0 else (npm_low + npm_mod + npm_high + npm_crit),
        )
    )

    if npm_err:
        failures.append(f"npm audit failed: {npm_err}")
    elif npm_total < 0 or npm_policy < 0:
        failures.append("npm audit returned invalid/error count (-1)")
    elif npm_policy > 0 or npm_low > 0 or npm_mod > 0 or npm_high > 0 or npm_crit > 0:
        failures.append(
            f"npm audit found {max(npm_policy, npm_low + npm_mod + npm_high + npm_crit)} "
            f"policy-relevant vulnerabilities "
            f"(critical={npm_crit}, high={npm_high}, moderate={npm_mod}, low={npm_low})"
        )

    osv_npm = sec.get("osvNpm", [])
    if osv_npm:
        failures.append(f"OSV.dev reported {len(osv_npm)} npm advisory(ies)")

    osv_cargo = sec.get("osvCargo", [])
    osv_cargo_actionable = [a for a in osv_cargo if not a.get("informational", False)]
    if osv_cargo_actionable:
        failures.append(f"OSV.dev reported {len(osv_cargo_actionable)} Cargo advisory(ies)")

    npm_direct = report.get("npmDirect", [])
    cargo_direct = report.get("cargoDirect", [])
    npm_trans = report.get("npmTransitiveTooNew", [])
    if any(r.get("lockedTooNew") for r in npm_direct):
        failures.append("Direct npm dependency violates cooldown window")
    if any(r.get("lockedTooNew") for r in cargo_direct):
        failures.append("Direct Cargo crate violates cooldown window")
    if npm_trans:
        failures.append(f"{len(npm_trans)} transitive npm package(s) violate cooldown window")

    mismatches = report.get("tauriParityMismatches", [])
    if mismatches:
        failures.append(f"{len(mismatches)} Tauri Rust/JS parity mismatch(es)")

    cargo_yanked = report.get("cargoYanked", [])
    if cargo_yanked or any(r.get("lockedYanked") for r in cargo_direct):
        failures.append("Yanked Cargo crate detected in Cargo.lock")

    return failures


def print_table(
    c: Color,
    title: str,
    rows: list[dict[str, Any]],
) -> None:
    print(f"\n{c.bold(title)}")
    print(f"  {'Package':28} {'Locked':18} {'Eligible (<=cutoff)':24} {'Major (<=cutoff)':22} {'Cooling down (>cutoff)'}")
    print("  " + "-" * 114)
    for r in rows:
        locked_s = f"{r['locked']} ({r['lockedPublished']})"
        if r["lockedTooNew"]:
            locked_disp = c.red(f"{locked_s} <COOLDOWN")
            pad_locked = 18
        elif r["lockedYanked"]:
            locked_disp = c.red(f"{locked_s} YANKED")
            pad_locked = 18
        else:
            locked_disp = locked_s
            pad_locked = 18

        ec = r["eligibleCompat"]
        ec_s = c.green(f"{ec['version']} ({ec['published']})") if ec else c.dim("-")

        em = r["eligibleMajor"]
        em_s = c.cyan(f"{em['version']} ({em['published']})") if em else c.dim("-")

        cool = r["coolingCompat"] or r["coolingMajor"]
        if cool:
            tag = "major " if (not r["coolingCompat"] and r["coolingMajor"]) else ""
            cool_s = c.yellow(f"{tag}{cool['version']} (ready {cool['readyOn']})")
        else:
            cool_s = c.dim("-")

        # Clean column alignment accounting for ANSI escape codes
        def pad(raw: str, visible_len: int, width: int) -> str:
            return raw + (" " * max(1, width - visible_len))

        locked_vis = len(locked_s) + (10 if r["lockedTooNew"] else (7 if r["lockedYanked"] else 0))
        ec_vis = len(f"{ec['version']} ({ec['published']})") if ec else 1
        em_vis = len(f"{em['version']} ({em['published']})") if em else 1

        print(
            "  "
            + f"{r['name']:28} "
            + pad(locked_disp, locked_vis, pad_locked + 4)
            + pad(ec_s, ec_vis, 25)
            + pad(em_s, em_vis, 23)
            + cool_s
        )


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Check RapidSelect npm & Cargo dependencies against cooldown, parity, yank, and security rules."
    )
    parser.add_argument(
        "--cooldown-days",
        type=int,
        default=14,
        help="Minimum release age in days before non-security updates are eligible (default: 14).",
    )
    parser.add_argument(
        "--all-npm",
        action="store_true",
        help="Also verify release age of all transitive non-platform npm packages in package-lock.json.",
    )
    parser.add_argument(
        "--skip-yank",
        action="store_true",
        help="Skip full crates.io sparse-index yank scan.",
    )
    parser.add_argument(
        "--skip-osv",
        action="store_true",
        help="Skip live OSV.dev & npm audit security checks.",
    )
    parser.add_argument(
        "--strict",
        action="store_true",
        help="Exit with code 1 on any cooldown violation, Tauri mismatch, yanked crate, or security vulnerability.",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        dest="json_out",
        help="Emit full structured report as JSON.",
    )
    parser.add_argument(
        "--no-color",
        action="store_true",
        help="Disable ANSI color output.",
    )
    args = parser.parse_args()

    repo_root = Path(__file__).resolve().parent.parent
    pkg_json_path = repo_root / "package.json"
    npm_lock_path = repo_root / "package-lock.json"
    cargo_toml_path = repo_root / "src-tauri" / "Cargo.toml"
    cargo_lock_path = repo_root / "src-tauri" / "Cargo.lock"

    for required in (pkg_json_path, npm_lock_path, cargo_toml_path, cargo_lock_path):
        if not required.is_file():
            print(f"Error: missing required file {required}", file=sys.stderr)
            return 2

    now = dt.datetime.now(dt.timezone.utc)
    cutoff = now - dt.timedelta(days=args.cooldown_days)
    cutoff_iso = cutoff.strftime("%Y-%m-%dT23:59:59Z")
    c = Color(enabled=sys.stdout.isatty() and not args.no_color and not args.json_out)

    pkg_json = json.loads(pkg_json_path.read_text(encoding="utf-8"))
    direct_npm = sorted(
        set(pkg_json.get("dependencies", {}).keys())
        | set(pkg_json.get("devDependencies", {}).keys())
    )
    top_npm, all_npm, npm_deprecated = load_npm_lock(npm_lock_path)

    direct_cargo = load_direct_cargo_deps(cargo_toml_path)
    cargo_lock = load_cargo_lock(cargo_lock_path)

    if not args.json_out:
        print(
            c.bold(
                f"RapidSelect Dependency Policy Check — {now.strftime('%Y-%m-%d')} "
                f"(cooldown: {args.cooldown_days}d, cutoff: <= {cutoff.strftime('%Y-%m-%d')})"
            )
        )
        print(c.dim("Querying npm registry, crates.io, sparse index, and OSV.dev..."))

    npm_direct_report, npm_direct_errors = check_npm_direct(
        direct_npm, top_npm, cutoff, args.cooldown_days
    )
    cargo_direct_report, cargo_direct_errors = check_cargo_direct(
        direct_cargo, cargo_lock, cutoff, args.cooldown_days
    )
    npm_transitive_too_new: list[dict[str, str]] = []
    npm_transitive_errors: list[str] = []
    if args.all_npm:
        npm_transitive_too_new, npm_transitive_errors = check_npm_transitive_age(
            all_npm, set(direct_npm), cutoff
        )
    tauri_mismatches = check_tauri_parity(top_npm, cargo_lock)

    cargo_yanked: list[dict[str, str]] = []
    yank_errors: list[str] = []
    if not args.skip_yank:
        cargo_yanked, yank_errors = check_cargo_yanks(cargo_lock)

    osv_npm: list[dict[str, Any]] = []
    osv_npm_errors: list[str] = []
    osv_cargo: list[dict[str, Any]] = []
    osv_cargo_errors: list[str] = []
    npm_audit: dict[str, Any] = {
        "total": 0,
        "low": 0,
        "moderate": 0,
        "high": 0,
        "critical": 0,
        "info": 0,
        "policyRelevant": 0,
        "highOrCritical": 0,
        "error": None,
    }
    if not args.skip_osv:
        osv_npm, osv_npm_errors = query_osv("npm", all_npm)
        osv_cargo, osv_cargo_errors = query_osv("crates.io", cargo_lock)
        npm_audit = run_npm_audit()

    report = {
        "checkedAt": now.isoformat(),
        "cooldownDays": args.cooldown_days,
        "cutoffDate": cutoff.strftime("%Y-%m-%d"),
        "npmDirect": npm_direct_report,
        "npmTransitiveTooNew": npm_transitive_too_new,
        "npmDeprecated": [
            {"name": n, "version": v, "message": m} for n, v, m in npm_deprecated
        ],
        "cargoDirect": cargo_direct_report,
        "cargoYanked": cargo_yanked,
        "tauriParityMismatches": tauri_mismatches,
        "security": {
            "npmAuditTotal": npm_audit["total"],
            "npmAuditLow": npm_audit["low"],
            "npmAuditModerate": npm_audit["moderate"],
            "npmAuditHigh": npm_audit["high"],
            "npmAuditCritical": npm_audit["critical"],
            "npmAuditPolicyRelevant": npm_audit["policyRelevant"],
            "npmAuditHighOrCritical": npm_audit["highOrCritical"],
            "npmAuditError": npm_audit["error"],
            "osvNpm": osv_npm,
            "osvCargo": osv_cargo,
        },
        "errors": {
            "npmDirect": npm_direct_errors,
            "npmTransitive": npm_transitive_errors,
            "cargoDirect": cargo_direct_errors,
            "cargoYanks": yank_errors,
            "osvNpm": osv_npm_errors,
            "osvCargo": osv_cargo_errors,
            "npmAudit": [npm_audit["error"]] if npm_audit["error"] else [],
        },
    }

    if args.json_out:
        print(json.dumps(report, indent=2))
    else:
        sec = 1
        print_table(c, f"{sec}. Direct npm Dependencies ({len(npm_direct_report)})", npm_direct_report)
        if npm_direct_errors:
            print(f"  {c.red('ERROR:')} {len(npm_direct_errors)} npm registry lookup error(s); e.g. {npm_direct_errors[0]}")
        sec += 1
        print_table(c, f"{sec}. Direct Cargo Crates ({len(cargo_direct_report)})", cargo_direct_report)
        if cargo_direct_errors:
            print(f"  {c.red('ERROR:')} {len(cargo_direct_errors)} crates.io lookup error(s); e.g. {cargo_direct_errors[0]}")

        if args.all_npm:
            sec += 1
            print(f"\n{c.bold(f'{sec}. Transitive npm Cooldown Check')}")
            if npm_transitive_errors:
                print(
                    f"  {c.red('ERROR:')} {len(npm_transitive_errors)} transitive npm lookup error(s); "
                    f"e.g. {npm_transitive_errors[0]}"
                )
            elif npm_transitive_too_new:
                for item in npm_transitive_too_new:
                    print(
                        f"  {c.red('TOO NEW:')} {item['name']}@{item['version']} "
                        f"(published {item['published']})"
                    )
            else:
                print(f"  {c.green('OK:')} 0 transitive npm packages published after {cutoff.strftime('%Y-%m-%d')}.")

        sec += 1
        print(f"\n{c.bold(f'{sec}. Tauri Rust <-> JS Parity')}")
        if tauri_mismatches:
            for m in tauri_mismatches:
                print(
                    f"  {c.red('MISMATCH:')} {m['crate']}@{m['crateVersion']} vs "
                    f"{m['npm']}@{m['npmVersion']}"
                )
        else:
            print(f"  {c.green('OK:')} Rust crates and @tauri-apps/* npm packages match major.minor.")

        if not args.skip_yank:
            sec += 1
            print(f"\n{c.bold(f'{sec}. Yanked / Deprecated Check ({len(cargo_lock)} crates, {len(all_npm)} npm)')}")
            if cargo_yanked:
                for y in cargo_yanked:
                    print(f"  {c.yellow('YANKED (Cargo):')} {y['name']}@{y['version']}")
            if yank_errors:
                print(
                    f"  {c.red('ERROR:')} {len(yank_errors)} crates.io sparse-index lookup error(s); "
                    f"e.g. {yank_errors[0]}"
                )
            elif not cargo_yanked:
                print(f"  {c.green('OK:')} 0 yanked crates in Cargo.lock.")
            if npm_deprecated:
                for n, v, msg in npm_deprecated:
                    print(f"  {c.yellow('DEPRECATED (npm):')} {n}@{v} — {msg}")
            else:
                print(f"  {c.green('OK:')} 0 deprecated npm packages in package-lock.json.")

        if not args.skip_osv:
            sec += 1
            print(f"\n{c.bold(f'{sec}. Security Advisories (OSV.dev + npm audit — exempt from {args.cooldown_days}d cooldown)')}")
            if npm_audit["error"] or npm_audit["total"] < 0 or npm_audit["policyRelevant"] < 0:
                print(f"  {c.red('ERROR:')} npm audit failed: {npm_audit['error'] or 'unparseable output'}")
            elif npm_audit["policyRelevant"] == 0:
                print(f"  {c.green('OK:')} npm audit found 0 vulnerabilities.")
            else:
                print(
                    f"  {c.red('ALERT:')} npm audit found {npm_audit['policyRelevant']} vulnerabilities "
                    f"(critical: {npm_audit['critical']}, high: {npm_audit['high']}, "
                    f"moderate: {npm_audit['moderate']}, low: {npm_audit['low']})."
                )

            if osv_npm_errors:
                print(
                    f"  {c.red('ERROR:')} OSV.dev npm query failed ({len(osv_npm_errors)} error(s); "
                    f"e.g. {osv_npm_errors[0]})"
                )
            if osv_npm:
                for a in osv_npm:
                    fix_s = f" -> fix: {', '.join(a['fixed'])}" if a["fixed"] else ""
                    print(
                        f"  {c.red('OSV (npm):')} {a['name']}@{a['version']} [{a['id']}, {a['published']}] "
                        f"{a['summary']}{fix_s}"
                    )
            elif not osv_npm_errors:
                print(f"  {c.green('OK:')} OSV.dev found 0 advisories across {len(all_npm)} npm packages.")

            if osv_cargo_errors:
                print(
                    f"  {c.red('ERROR:')} OSV.dev Cargo query failed ({len(osv_cargo_errors)} error(s); "
                    f"e.g. {osv_cargo_errors[0]})"
                )
            if osv_cargo:
                for a in osv_cargo:
                    label = c.yellow("INFO (Cargo):") if a["informational"] else c.red("OSV (Cargo):")
                    fix_s = f" -> fix: {', '.join(a['fixed'])}" if a["fixed"] else ""
                    print(
                        f"  {label} {a['name']}@{a['version']} [{a['id']}, {a['published']}] "
                        f"{a['summary']}{fix_s}"
                    )
            elif not osv_cargo_errors:
                print(f"  {c.green('OK:')} OSV.dev found 0 advisories across {len(cargo_lock)} Cargo crates.")

        # Actionable summary
        npm_elig = [r for r in npm_direct_report if r["eligibleCompat"]]
        cargo_elig = [r for r in cargo_direct_report if r["eligibleCompat"]]
        print(f"\n{c.bold('Summary & Suggested Commands')}")
        print(
            f"  Eligible compatible updates (<= {cutoff.strftime('%Y-%m-%d')}): "
            f"{len(npm_elig)} npm, {len(cargo_elig)} Cargo"
        )
        if npm_elig:
            specs = " ".join(f"{r['name']}@{r['eligibleCompat']['version']}" for r in npm_elig)
            print(f"  {c.dim('npm:')}   npm install --before={cutoff_iso} {specs}")
        if cargo_elig:
            cmds = " && ".join(
                f"cargo update --manifest-path src-tauri/Cargo.toml -p {r['name']} --precise {r['eligibleCompat']['version']}"
                for r in cargo_elig
            )
            print(f"  {c.dim('Cargo:')} {cmds}")
        print(
            f"  {c.dim('Note:')}  Keep tauri / @tauri-apps/api / @tauri-apps/cli on the same major.minor."
        )

    # Exit code determination (fail-closed under --strict)
    strict_failures = evaluate_strict_failures(report)
    if args.strict and strict_failures:
        if not args.json_out:
            print(f"\n{c.red('STRICT CHECK FAILED:')}", file=sys.stderr)
            for reason in strict_failures:
                print(f"  - {reason}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
