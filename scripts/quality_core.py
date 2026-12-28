#!/usr/bin/env python3
"""Quality checks: one command, a committed baseline, and a scorecard.

Usage:
    python3 scripts/quality.py                 # run every check
    python3 scripts/quality.py --skip NAME ... # skip checks (CI skips ones it runs elsewhere)
    python3 scripts/quality.py --update-baseline

Rules (also in QUALITY.md and AGENTS.md):
* A gate check must pass every time.
* A ratchet check may not get worse than quality/baseline.json.
* --update-baseline only records improvements. Lowering a baseline means
  editing quality/baseline.json by hand and saying why in the pull request.
* Never raise a score by deleting or weakening tests or hiding warnings.

Only the Python standard library is used. The tools each check calls are
listed in QUALITY.md.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import time
from dataclasses import dataclass, field
from pathlib import Path
from collections.abc import Callable

ROOT = Path(__file__).resolve().parent.parent
BASELINE = ROOT / "quality" / "baseline.json"
REPORT_DIR = ROOT / "target" / "quality"


@dataclass
class Result:
    value: float | int | str | None
    ok: bool
    detail: str = ""


@dataclass
class Check:
    name: str
    title: str
    run: Callable[[], Result]
    # "gate": must pass. "higher"/"lower": ratchet against the baseline.
    kind: str = "gate"
    # Allowed slack for ratchets (for example, coverage may dip 0.5 points).
    slack: float = 0.0
    extra: dict = field(default_factory=dict)


def sh(cmd: list[str] | str, *, cwd: Path | None = None, env: dict | None = None,
       check: bool = False, capture: bool = True) -> subprocess.CompletedProcess:
    """Run a command; print it first so the log shows what happened."""
    shown = cmd if isinstance(cmd, str) else " ".join(cmd)
    print(f"  $ {shown}", flush=True)
    full_env = os.environ.copy()
    if env:
        full_env.update(env)
    proc = subprocess.run(
        cmd, cwd=cwd or ROOT, env=full_env, shell=isinstance(cmd, str),
        text=True, capture_output=capture,
    )
    if check and proc.returncode != 0:
        tail = (proc.stdout or "")[-3000:] + (proc.stderr or "")[-3000:]
        raise RuntimeError(f"command failed ({proc.returncode}): {shown}\n{tail}")
    return proc


def need(tool: str) -> str | None:
    """Return None if a tool is on PATH, else a message saying how to get it."""
    if shutil.which(tool):
        return None
    return f"{tool} is not installed (see QUALITY.md, 'Tools')"


# ---------------------------------------------------------------- shared checks

def gitleaks_check() -> Result:
    """Secrets in the git history and the working tree."""
    missing = need("gitleaks")
    if missing:
        return Result(None, False, missing)
    findings = 0
    details = []
    report = REPORT_DIR / "gitleaks.json"
    for mode in (["git"], ["dir"]):
        proc = sh(["gitleaks", *mode, ".", "--no-banner", "--redact",
                   "--report-format", "json", "--report-path", str(report),
                   "--exit-code", "0"])
        try:
            items = json.loads(report.read_text() or "[]")
        except (OSError, json.JSONDecodeError):
            return Result(None, False, f"gitleaks {mode[0]} gave no report: {proc.stderr[-500:]}")
        findings += len(items)
        details += [f"{i.get('File')}:{i.get('StartLine')} {i.get('RuleID')}" for i in items[:10]]
    return Result(findings, findings == 0, "; ".join(details) or "no secrets found")


def count_rust_unsafe(dirs: list[str]) -> tuple[int, list[str]]:
    """Count `unsafe` blocks, fns and impls in our own Rust code, and list any
    that lack a `// SAFETY:` comment in the three lines above."""
    count, undocumented = 0, []
    pattern = re.compile(r"\bunsafe\s*(\{|fn\b|impl\b|extern\b)")
    for d in dirs:
        for path in sorted((ROOT / d).rglob("*.rs")):
            if "target" in path.parts:
                continue
            lines = path.read_text(errors="replace").splitlines()
            for i, line in enumerate(lines):
                code = line.split("//", 1)[0]
                if pattern.search(code):
                    count += 1
                    above = " ".join(lines[max(0, i - 3):i + 1])
                    if "SAFETY:" not in above and "# Safety" not in above:
                        undocumented.append(f"{path.relative_to(ROOT)}:{i + 1}")
    return count, undocumented


def clippy_lint_counts(lints: list[str], extra_args: list[str] | None = None,
                       exclude_prefixes: tuple[str, ...] = ("third_party/",)) -> dict[str, int]:
    """Count warnings for the given clippy lints in non-test code of workspace members."""
    # Cargo replays cached lint results from earlier clippy runs with other
    # flags, so clear the workspace members' check results first.
    meta = json.loads(sh(["cargo", "metadata", "--no-deps", "--format-version", "1", "--locked"],
                         check=True).stdout)
    clean = ["cargo", "clean", "--quiet"]
    for pkg in meta["packages"]:
        clean += ["-p", pkg["name"]]
    sh(clean, check=True)
    args = ["cargo", "clippy", "--workspace", "--locked", "--no-deps",
            "--message-format=json", *(extra_args or []), "--"]
    for lint in lints:
        args += ["-W", f"clippy::{lint}"]
    proc = sh(args)
    counts = {lint: 0 for lint in lints}
    seen = set()
    for line in proc.stdout.splitlines():
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            continue
        if msg.get("reason") != "compiler-message":
            continue
        m = msg["message"]
        code = (m.get("code") or {}).get("code") or ""
        lint = code.removeprefix("clippy::")
        if lint not in counts or not m.get("spans"):
            continue
        span = m["spans"][0]
        file = span["file_name"]
        if file.startswith(exclude_prefixes) or file.startswith("/"):
            continue
        key = (lint, file, span["line_start"], span["column_start"])
        if key in seen:
            continue
        seen.add(key)
        counts[lint] += 1
    if proc.returncode != 0 and not seen:
        raise RuntimeError("clippy failed:\n" + proc.stderr[-3000:])
    return counts


def cargo_deny_check() -> Result:
    missing = need("cargo-deny")
    if missing:
        return Result(None, False, missing)
    proc = sh(["cargo", "deny", "--locked", "check", "advisories", "bans", "licenses", "sources"])
    out = proc.stderr + proc.stdout
    errors = re.findall(r"^error\[([a-z-]+)\]", out, flags=re.M)
    summary = re.findall(r"(advisories|bans|licenses|sources) (ok|FAILED)", out)
    detail = ", ".join(f"{k} {v}" for k, v in summary) or out[-500:]
    if errors:
        detail += " | " + ", ".join(sorted(set(errors)))
    return Result(len(errors), proc.returncode == 0, detail)


def llvm_cov(extra: list[str], ignore_regex: str | None = None) -> tuple[Result, Result]:
    """Run the tests under cargo-llvm-cov; return (tests, line coverage)."""
    missing = need("cargo-llvm-cov")
    if missing:
        r = Result(None, False, missing)
        return r, r
    out_json = REPORT_DIR / "coverage.json"
    args = ["cargo", "llvm-cov", "--locked", *extra, "--json", "--summary-only",
            "--output-path", str(out_json)]
    if ignore_regex:
        args += ["--ignore-filename-regex", ignore_regex]
    proc = sh(args)
    log = proc.stdout + proc.stderr
    (REPORT_DIR / "tests.log").write_text(log)
    passed = sum(int(n) for n in re.findall(r"test result: \w+\. (\d+) passed", log))
    failed = sum(int(n) for n in re.findall(r"(\d+) failed;", log))
    tests_ok = proc.returncode == 0 and failed == 0
    tests = Result(passed, tests_ok, f"{passed} passed, {failed} failed"
                   + ("" if tests_ok else " | see target/quality/tests.log"))
    try:
        data = json.loads(out_json.read_text())
        pct = round(data["data"][0]["totals"]["lines"]["percent"], 1)
        cov = Result(pct, True, f"{pct}% of lines")
    except (OSError, KeyError, json.JSONDecodeError):
        cov = Result(None, False, "no coverage report (tests may have failed)")
    return tests, cov


# ---------------------------------------------------------------- runner

def compare(check: Check, result: Result, baseline: dict) -> tuple[bool, str]:
    """Apply gate or ratchet rules. Returns (passed, note)."""
    if not result.ok and check.kind == "gate":
        return False, "gate failed"
    if result.value is None:
        return False, "no value measured"
    if check.kind == "gate":
        return True, ""
    base = baseline.get(check.name)
    if base is None:
        return True, "no baseline yet"
    if not result.ok:
        return False, "check failed"
    if check.kind == "higher" and result.value < base - check.slack:
        return False, f"worse than baseline {base}"
    if check.kind == "lower" and result.value > base + check.slack:
        return False, f"worse than baseline {base}"
    return True, f"baseline {base}"


def main(checks: list[Check], project: str) -> int:
    parser = argparse.ArgumentParser(description=f"{project} quality checks")
    parser.add_argument("--skip", nargs="*", default=[], help="check names to skip")
    parser.add_argument("--only", nargs="*", default=[], help="run only these checks")
    parser.add_argument("--update-baseline", action="store_true",
                        help="record improved ratchet values in quality/baseline.json")
    parser.add_argument("--list", action="store_true", help="list the checks and exit")
    args = parser.parse_args()

    if args.list:
        for c in checks:
            print(f"{c.name:14} {c.kind:7} {c.title}")
        return 0

    REPORT_DIR.mkdir(parents=True, exist_ok=True)
    baseline = json.loads(BASELINE.read_text()) if BASELINE.exists() else {}
    rows, failures = [], 0
    for c in checks:
        if c.name in args.skip or (args.only and c.name not in args.only):
            rows.append({"name": c.name, "title": c.title, "status": "skipped"})
            continue
        print(f"\n== {c.name}: {c.title}", flush=True)
        start = time.time()
        try:
            result = c.run()
        except Exception as exc:  # noqa: BLE001 - a crashed check is a failed check
            result = Result(None, False, f"error: {exc}"[-1500:])
        passed, note = compare(c, result, baseline)
        failures += not passed
        rows.append({
            "name": c.name, "title": c.title, "kind": c.kind,
            "value": result.value, "baseline": baseline.get(c.name),
            "status": "pass" if passed else "FAIL", "note": note,
            "detail": result.detail, "seconds": round(time.time() - start, 1),
        })
        print(f"   -> {'pass' if passed else 'FAIL'}: {result.value} ({result.detail}) {note}")

    report = {"project": project, "generated": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
              "checks": rows}
    (REPORT_DIR / "report.json").write_text(json.dumps(report, indent=2) + "\n")

    print("\n| Check | Kind | Value | Baseline | Status |\n|---|---|---|---|---|")
    for r in rows:
        print(f"| {r['name']} | {r.get('kind', '')} | {r.get('value', '')} | "
              f"{r.get('baseline', '')} | {r['status']} |")

    if args.update_baseline:
        changed = False
        for c, r in zip(checks, rows, strict=True):
            if c.kind not in ("higher", "lower") or r.get("value") is None or r["status"] != "pass":
                continue
            old = baseline.get(c.name)
            better = old is None or (r["value"] > old if c.kind == "higher" else r["value"] < old)
            if better:
                baseline[c.name] = r["value"]
                changed = True
                print(f"baseline {c.name}: {old} -> {r['value']}")
        if changed:
            BASELINE.parent.mkdir(exist_ok=True)
            BASELINE.write_text(json.dumps(baseline, indent=2, sort_keys=True) + "\n")

    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a") as fh:
            fh.write(f"### {project} quality\n\n| Check | Value | Baseline | Status | Detail |\n"
                     "|---|---|---|---|---|\n")
            for r in rows:
                fh.write(f"| {r['name']} | {r.get('value', '')} | {r.get('baseline', '')} | "
                         f"{r['status']} | {str(r.get('detail', ''))[:150]} |\n")

    print(f"\n{failures} check(s) failed" if failures else "\nall checks passed")
    return 1 if failures else 0
