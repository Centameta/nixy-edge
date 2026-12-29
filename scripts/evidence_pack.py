#!/usr/bin/env python3
"""Build an evidence pack for one nixy-edge component from real runs.

    python3 scripts/evidence_pack.py wire-protocol            # build the pack
    python3 scripts/evidence_pack.py wire-protocol --check    # also fail on broken links
    python3 scripts/evidence_pack.py --list                   # components

The pack goes to target/evidence/<component>-<version>-<commit>/ plus a .tar.gz
next to it. It holds the component's requirements, hazards and known limits
(Sphinx-Needs records in docs/evidence/), the test run that verifies them, line
coverage, the SBOM, component-level quality checks, the tool versions, and a
manifest with a SHA-256 for every file.

Everything in the pack comes from the run that made it. The pack collects
evidence; it does not certify, qualify or approve anything. See
docs/evidence/README.md.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tarfile
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from quality_core import ROOT, count_rust_unsafe, need, sh  # noqa: E402

EVIDENCE_DIR = ROOT / "docs" / "evidence"
COMPONENTS = EVIDENCE_DIR / "components.json"
OUT_ROOT = ROOT / "target" / "evidence"
PANIC_LINTS = ["unwrap_used", "expect_used", "panic", "unimplemented", "todo"]
DISCLAIMER = (
    "This pack collects evidence from real runs. It does not certify, qualify or approve "
    "this component, and it is not a safety or security claim. Records marked "
    "`reviewed_by: none` have not been reviewed by a person."
)


# ---------------------------------------------------------------- inputs

def git_info(path: str) -> dict:
    def out(*args: str) -> str:
        proc = sh(["git", *args])
        return proc.stdout.strip() if proc.returncode == 0 else ""
    status = out("status", "--porcelain", "--", path, "docs/evidence", "scripts")
    return {
        "commit": out("rev-parse", "HEAD"),
        "commit_time": out("show", "-s", "--format=%cI", "HEAD"),
        "branch": out("rev-parse", "--abbrev-ref", "HEAD"),
        "component_tree": out("rev-parse", f"HEAD:{path}"),
        "uncommitted_changes": bool(status),
        "uncommitted_files": status.splitlines(),
    }


def crate_version(crate: str) -> str:
    meta = json.loads(sh(["cargo", "metadata", "--no-deps", "--format-version", "1", "--locked"],
                         check=True).stdout)
    for pkg in meta["packages"]:
        if pkg["name"] == crate:
            return pkg["version"]
    raise SystemExit(f"crate {crate} is not a workspace member")


def build_records(out: Path, prefix: str) -> dict[str, dict]:
    """Build docs/evidence with Sphinx-Needs and return this component's records by ID."""
    build_dir = out / "_sphinx"
    proc = sh([sys.executable, "-m", "sphinx", "-b", "needs", "-q", "-W",
               str(EVIDENCE_DIR), str(build_dir)])
    if proc.returncode != 0:
        raise SystemExit("Sphinx-Needs build failed (pip install -r docs/evidence/requirements.txt):\n"
                         + proc.stdout[-2000:] + proc.stderr[-2000:])
    data = json.loads((build_dir / "needs.json").read_text())
    needs = data["versions"][data["current_version"]]["needs"]
    shutil.copy(build_dir / "needs.json", out / "needs.json")
    shutil.rmtree(build_dir)
    return {k: v for k, v in needs.items() if k.startswith(prefix)}


def split_ids(value) -> list[str]:
    if isinstance(value, list):
        return [v.strip() for v in value if v.strip()]
    return [v.strip() for v in (value or "").split(",") if v.strip()]


# ---------------------------------------------------------------- runs

RUNNING = re.compile(r"^\s*Running (?:unittests )?(\S+)")
DOCTESTS = re.compile(r"^\s*Doc-tests (\S+)")
RESULT = re.compile(r"^test (.+?) \.\.\. (ok|FAILED|ignored)")


def parse_test_log(log: str) -> dict[str, str]:
    """Map `<binary>::<test path>` to ok / FAILED / ignored from libtest output."""
    results, binary = {}, "?"
    for line in log.splitlines():
        if m := RUNNING.match(line):
            src = m.group(1)
            binary = "lib" if src.startswith("src/lib.rs") else (
                "main" if src.startswith("src/main.rs") else Path(src).stem)
        elif m := DOCTESTS.match(line):
            binary = "doc"
        elif m := RESULT.match(line):
            results[f"{binary}::{m.group(1)}"] = m.group(2)
    return results


def run_tests(crate: str, path: str, out: Path) -> tuple[dict[str, str], dict]:
    """Run the crate's tests, then measure line coverage with cargo-llvm-cov.

    Results come from the plain `cargo test` run, whose log names each test
    binary. Coverage comes from a second run under cargo-llvm-cov; if any test
    fails there, the coverage run is reported as failed too.
    """
    env = {"CARGO_TERM_COLOR": "never"}
    # Cargo prints "Running <binary>" on stderr and libtest prints results on
    # stdout; merge them so each result stays under its binary.
    cmd = ["cargo", "test", "--locked", "-p", crate, "--", "--test-threads=1"]
    print(f"  $ {' '.join(cmd)}", flush=True)
    proc = subprocess.run(cmd, cwd=ROOT, env={**os.environ, **env}, text=True,
                          stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    log = proc.stdout
    (out / "tests.log").write_text(log)
    results = parse_test_log(log)
    if proc.returncode != 0 and not any(v == "FAILED" for v in results.values()):
        results["build::tests"] = "FAILED"

    if need("cargo-llvm-cov") is not None:
        return results, {"measured": False, "reason": "cargo-llvm-cov is not installed"}
    cov_json = out / "coverage.json"
    cov = sh(["cargo", "llvm-cov", "--locked", "-p", crate, "--json", "--summary-only",
              "--output-path", str(cov_json), "--", "--test-threads=1"], env=env)
    (out / "coverage.log").write_text(cov.stdout + cov.stderr)
    own = str(ROOT / path)
    try:
        data = json.loads(cov_json.read_text())["data"][0]
        mine = [f for f in data["files"] if str(Path(f["filename"]).resolve()).startswith(own)]
        covered = sum(f["summary"]["lines"]["covered"] for f in mine)
        count = sum(f["summary"]["lines"]["count"] for f in mine)
        coverage = {
            "measured": True, "kind": "host line coverage (LLVM source-based)",
            "run_ok": cov.returncode == 0,
            "line_percent": round(100 * covered / count, 1) if count else None,
            "lines_covered": covered, "lines_total": count,
            "files": {str(Path(f["filename"]).resolve().relative_to(ROOT)):
                      round(f["summary"]["lines"]["percent"], 1) for f in mine},
        }
    except (OSError, KeyError, IndexError, ValueError, json.JSONDecodeError):
        coverage = {"measured": False, "reason": "cargo llvm-cov wrote no report"}
    return results, coverage


def run_builds(builds: dict[str, list[str]], out: Path) -> dict[str, str]:
    results, log = {}, []
    for name, cmd in builds.items():
        proc = sh(cmd, env={"CARGO_TERM_COLOR": "never"})
        results[f"build::{name}"] = "ok" if proc.returncode == 0 else "FAILED"
        log.append(f"$ {' '.join(cmd)}\nexit {proc.returncode}\n{proc.stderr[-4000:]}\n")
    (out / "builds.log").write_text("\n".join(log))
    return results


def make_sbom(path: str, crate: str, out: Path) -> dict:
    missing = need("cargo-cyclonedx")
    if missing:
        return {"made": False, "reason": missing}
    # cargo-cyclonedx writes one file next to every workspace member's
    # Cargo.toml. Keep ours and remove only the files this run created.
    before = {p for p in ROOT.rglob("*.cdx.json") if "target" not in p.parts}
    proc = sh(["cargo", "cyclonedx", "--manifest-path", f"{path}/Cargo.toml",
               "--format", "json", "--spec-version", "1.5"])
    created = {p for p in ROOT.rglob("*.cdx.json") if "target" not in p.parts} - before
    ours = ROOT / path / f"{crate}.cdx.json"
    result = {"made": False, "reason": proc.stderr[-1000:]}
    if proc.returncode == 0 and ours.exists():
        shutil.copy(ours, out / "sbom.cdx.json")
        bom = json.loads(ours.read_text())
        result = {"made": True, "format": f"CycloneDX {bom.get('specVersion')}",
                  "components": sorted(f"{c['name']} {c.get('version', '')}".strip()
                                       for c in bom.get("components", []))}
    for p in created:
        p.unlink()
    return result


def quality_checks(crate: str, path: str, out: Path) -> dict:
    """Component-level versions of the Task 5 checks in QUALITY.md."""
    count, undocumented = count_rust_unsafe([path])
    proc = sh(["cargo", "clippy", "--locked", "-p", crate, "--no-deps", "--message-format=json",
               "--", *[a for lint in PANIC_LINTS for a in ("-W", f"clippy::{lint}")]])
    panics, seen = [], set()
    for line in proc.stdout.splitlines():
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            continue
        m = msg.get("message") if msg.get("reason") == "compiler-message" else None
        code = ((m or {}).get("code") or {}).get("code") or ""
        if not m or code.removeprefix("clippy::") not in PANIC_LINTS or not m.get("spans"):
            continue
        span = m["spans"][0]
        key = (span["file_name"], span["line_start"], code)
        if span["file_name"].startswith(path) and key not in seen:
            seen.add(key)
            panics.append(f"{span['file_name']}:{span['line_start']} {code}")
    checks = {
        "unsafe": {"value": count, "ok": not undocumented,
                   "detail": "unsafe sites in the component" + (
                       "; missing SAFETY comment: " + ", ".join(undocumented) if undocumented else "")},
        "panics": {"value": len(panics), "ok": proc.returncode == 0,
                   "detail": "unwrap/expect/panic/unimplemented/todo in non-test code",
                   "sites": panics},
    }
    workspace = ROOT / "target" / "quality" / "report.json"
    if workspace.exists():
        shutil.copy(workspace, out / "quality-workspace.json")
        checks["workspace_report"] = {
            "file": "quality-workspace.json",
            "generated": json.loads(workspace.read_text()).get("generated"),
            "note": "copied from the last `python3 scripts/quality.py` run on this machine; "
                    "it may be older than this pack",
        }
    return checks


def tool_versions() -> dict:
    def first_line(cmd: list[str]) -> str:
        if shutil.which(cmd[0]) is None:
            return "not installed"
        proc = sh(cmd)
        return (proc.stdout or proc.stderr).strip().splitlines()[0] if proc.returncode == 0 else "error"
    rustc = sh(["rustc", "-vV"]).stdout.strip()
    versions = {
        "rustc": rustc.splitlines()[0] if rustc else "error",
        "rustc_host": next((ln.split(": ", 1)[1] for ln in rustc.splitlines()
                            if ln.startswith("host:")), ""),
        "cargo": first_line(["cargo", "-V"]),
        "cargo-llvm-cov": first_line(["cargo-llvm-cov", "llvm-cov", "--version"]),
        "cargo-cyclonedx": first_line(["cargo-cyclonedx", "cyclonedx", "--version"]),
        "python": platform.python_version(),
        "os": platform.platform(),
    }
    try:
        import sphinx
        import sphinx_needs
        versions["sphinx"] = sphinx.__version__
        versions["sphinx-needs"] = sphinx_needs.__version__
    except ImportError:
        versions["sphinx-needs"] = "not installed"
    return versions


# ---------------------------------------------------------------- trace

def trace(records: dict[str, dict], results: dict[str, str]) -> tuple[list[dict], list[str], list[str]]:
    """Link each requirement to its test results; return (rows, problems, unlinked tests)."""
    rows, problems, linked = [], [], set()
    for rid, rec in sorted(records.items()):
        if rec["type"] == "req":
            tests = split_ids(rec.get("tests"))
            linked.update(tests)
            outcome = {t: results.get(t, "MISSING") for t in tests}
            if not tests:
                problems.append(f"{rid} has no tests")
            for t, r in outcome.items():
                if r == "MISSING":
                    problems.append(f"{rid}: {t} did not run (renamed or removed?)")
                elif r != "ok":
                    problems.append(f"{rid}: {t} {r}")
            status = "verified" if tests and all(r == "ok" for r in outcome.values()) else "NOT VERIFIED"
            rows.append({"id": rid, "type": "req", "title": rec["title"], "tests": outcome,
                         "status": status, "reviewed_by": rec.get("reviewed_by") or "none"})
        elif rec["type"] == "hazard":
            handled = split_ids(rec.get("mitigated_by"))
            if not handled:
                problems.append(f"{rid} has no mitigation record")
            for h in handled:
                if h not in records:
                    problems.append(f"{rid}: mitigation {h} does not exist")
            rows.append({"id": rid, "type": "hazard", "title": rec["title"], "mitigated_by": handled,
                         "status": "linked" if handled else "UNHANDLED",
                         "reviewed_by": rec.get("reviewed_by") or "none"})
        else:
            rows.append({"id": rid, "type": rec["type"], "title": rec["title"],
                         "status": "recorded", "reviewed_by": rec.get("reviewed_by") or "none"})
    unlinked = sorted(t for t in results if t not in linked and results[t] != "ignored")
    return rows, problems, unlinked


# ---------------------------------------------------------------- report

def write_report(out: Path, info: dict) -> None:
    rows = info["trace"]
    reqs = [r for r in rows if r["type"] == "req"]
    hazards = [r for r in rows if r["type"] == "hazard"]
    limits = [r for r in rows if r["type"] == "limit"]
    reviewed = sum(r["reviewed_by"].lower() != "none" for r in rows)
    cov = info["coverage"]
    lines = [
        f"# Evidence pack: {info['component']} {info['version']}",
        "",
        f"> {DISCLAIMER}",
        "",
        "## Identity",
        "",
        f"- Commit: `{info['git']['commit']}` ({info['git']['commit_time']}), branch `{info['git']['branch']}`",
        f"- Component tree: `{info['git']['component_tree']}`",
        f"- Uncommitted changes when built: {'YES: ' + ', '.join(info['git']['uncommitted_files']) if info['git']['uncommitted_changes'] else 'none'}",
        f"- Built: {info['generated']} by {info['prepared_by']}",
        "",
        "## Summary",
        "",
        f"- Requirements: {sum(r['status'] == 'verified' for r in reqs)} of {len(reqs)} verified by passing tests in this run",
        f"- Hazards: {sum(r['status'] == 'linked' for r in hazards)} of {len(hazards)} linked to a requirement that handles them",
        f"- Known limits: {len(limits)}",
        f"- Records reviewed by a person: {reviewed} of {len(rows)}",
        f"- Tests run: {len(info['results'])}, failed: {sum(v == 'FAILED' for v in info['results'].values())}",
        f"- Line coverage (host): {cov['line_percent']}%" if cov.get("measured") else f"- Line coverage: not measured ({cov.get('reason')})",
        f"- SBOM: {info['sbom']['format'] + ', ' + str(len(info['sbom']['components'])) + ' dependencies' if info['sbom'].get('made') else 'not made (' + info['sbom'].get('reason', '') + ')'}",
        f"- Trace problems: {len(info['problems'])}",
        "",
        "## Requirements and their tests",
        "",
        "| ID | Requirement | Tests (result) | Status | Reviewed by |",
        "|---|---|---|---|---|",
    ]
    for r in reqs:
        tests = "<br>".join(f"`{t}` {res}" for t, res in r["tests"].items())
        lines.append(f"| {r['id']} | {r['title']} | {tests} | {r['status']} | {r['reviewed_by']} |")
    lines += ["", "## Hazards and how each is handled", "",
              "| ID | Hazard | Handled by | Status |", "|---|---|---|---|"]
    for r in hazards:
        lines.append(f"| {r['id']} | {r['title']} | {', '.join(r['mitigated_by'])} | {r['status']} |")
    lines += ["", "## Known problems and limits", ""]
    lines += [f"- **{r['id']}** {r['title']}" for r in limits]
    lines += ["", "## Quality checks (component level, from QUALITY.md)", ""]
    for name, c in info["quality"].items():
        if name == "workspace_report":
            lines.append(f"- workspace report: `{c['file']}` generated {c['generated']} ({c['note']})")
        else:
            lines.append(f"- {name}: {c['value']} ({c['detail']}){'' if c['ok'] else ' FAILED'}")
    lines += ["", "## Tests not linked to a requirement", ""]
    lines += [f"- `{t}` {info['results'][t]}" for t in info["unlinked_tests"]] or ["- none"]
    if info["problems"]:
        lines += ["", "## Trace problems", ""] + [f"- {p}" for p in info["problems"]]
    lines += ["", "## Tools", ""] + [f"- {k}: {v}" for k, v in info["tools"].items()]
    lines += ["", "## Files", "",
              "`manifest.json` lists every file in this pack with its SHA-256. "
              "`needs.json` holds the full records from docs/evidence.", ""]
    (out / "evidence.md").write_text("\n".join(lines))


def write_manifest(out: Path) -> None:
    files = {}
    for p in sorted(out.rglob("*")):
        if p.is_file() and p.name != "manifest.json":
            files[str(p.relative_to(out))] = hashlib.sha256(p.read_bytes()).hexdigest()
    (out / "manifest.json").write_text(json.dumps({"sha256": files}, indent=2) + "\n")


# ---------------------------------------------------------------- main

def main() -> int:
    components = json.loads(COMPONENTS.read_text())
    parser = argparse.ArgumentParser(description="Build an evidence pack for one component")
    parser.add_argument("component", nargs="?", choices=sorted(components))
    parser.add_argument("--check", action="store_true",
                        help="exit 1 if a requirement is not verified, a hazard is unhandled, "
                             "a tool is missing or the SBOM could not be made")
    parser.add_argument("--list", action="store_true", help="list components and exit")
    args = parser.parse_args()
    if args.list or not args.component:
        for name, c in components.items():
            print(f"{name:20} {c['path']}")
        return 0

    comp = components[args.component]
    crate, path = comp["crate"], comp["path"]
    git = git_info(path)
    version = crate_version(crate)
    out = OUT_ROOT / f"{args.component}-{version}-{git['commit'][:12] or 'nogit'}"
    if out.exists():
        shutil.rmtree(out)
    out.mkdir(parents=True)

    print(f"== records ({comp['records']})", flush=True)
    records = build_records(out, comp["id_prefix"])
    print("== tests", flush=True)
    results, coverage = run_tests(crate, path, out)
    print("== builds", flush=True)
    results.update(run_builds(comp.get("builds", {}), out))
    print("== SBOM", flush=True)
    sbom = make_sbom(path, crate, out)
    print("== quality", flush=True)
    quality = quality_checks(crate, path, out)
    print("== trace", flush=True)
    rows, problems, unlinked = trace(records, results)
    if not sbom.get("made"):
        problems.append(f"SBOM not made: {sbom.get('reason', '')[:200]}")
    if not coverage.get("measured"):
        problems.append(f"coverage not measured: {coverage.get('reason')}")
    elif not coverage.get("run_ok"):
        problems.append("a test failed in the coverage run (see coverage.log)")
    problems += [f"quality {k} failed" for k, v in quality.items() if not v.get("ok", True)]

    info = {
        "component": args.component, "crate": crate, "path": path, "version": version,
        "generated": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "prepared_by": os.environ.get("NIXY_AGENT")
        or ("GitHub Actions run " + os.environ["GITHUB_RUN_ID"] if os.environ.get("GITHUB_RUN_ID")
            else "a local run (set NIXY_AGENT to name the agent or person)"),
        "statement": DISCLAIMER, "git": git, "tools": tool_versions(),
        "results": results, "coverage": coverage, "sbom": sbom, "quality": quality,
        "trace": rows, "problems": problems, "unlinked_tests": unlinked,
    }
    (out / "trace.json").write_text(json.dumps(info, indent=2) + "\n")
    write_report(out, info)
    write_manifest(out)
    tarball = out.parent / f"{out.name}.tar.gz"
    with tarfile.open(tarball, "w:gz") as tar:
        tar.add(out, arcname=out.name)

    print(f"\nEvidence pack: {out.relative_to(ROOT)}  ({tarball.name})")
    print(f"requirements verified: {sum(r['status'] == 'verified' for r in rows if r['type'] == 'req')}"
          f"/{sum(r['type'] == 'req' for r in rows)}; problems: {len(problems)}")
    for p in problems:
        print(f"  PROBLEM: {p}")
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a") as fh:
            fh.write((out / "evidence.md").read_text() + "\n")
    return 1 if args.check and problems else 0


if __name__ == "__main__":
    sys.exit(main())
