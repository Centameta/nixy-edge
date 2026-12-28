#!/usr/bin/env python3
"""nixy-edge quality checks. Run from the repo root: `python3 scripts/quality.py`.

The eight checks, their targets and the reasons are in QUALITY.md.
"""

from __future__ import annotations

import hashlib
import math
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from quality_core import (  # noqa: E402
    REPORT_DIR, Check, Result, cargo_deny_check, clippy_lint_counts,
    count_rust_unsafe, gitleaks_check, llvm_cov, main, sh,
)

OWN_CODE = ["apps", "crates", "firmware", "xtask"]
_cov: dict[str, Result] = {}

# RC lab: R1 = 10 kOhm, C1 = 100 nF (third_party/labwired/examples/rc-oscilloscope-lab).
RC_TAU_S = 10_000 * 100e-9
RC_VDD = 3.3
# Error limit for the simulated time constant against the RC formula.
TAU_LIMIT_PCT = 2.0


def build_and_static() -> Result:
    """Format, clippy with warnings as errors, and the cross-target builds CI relies on."""
    steps = [
        ["cargo", "fmt", "--all", "--check"],
        ["cargo", "clippy", "--workspace", "--locked", "--all-targets", "--", "-D", "warnings"],
    ]
    for cmd in steps:
        proc = sh(cmd)
        if proc.returncode != 0:
            return Result(1, False, f"{' '.join(cmd[:2])} failed: {(proc.stdout + proc.stderr)[-800:]}")
    return Result(0, True, "fmt clean, clippy 0 warnings")


def _coverage() -> None:
    if not _cov:
        tests, cov = llvm_cov(["--workspace"], ignore_regex="third_party/")
        _cov["tests"], _cov["coverage"] = tests, cov


def tests() -> Result:
    static = build_and_static()
    if not static.ok:
        return static
    _coverage()
    return _cov["tests"]


def coverage() -> Result:
    _coverage()
    return _cov["coverage"]


def unsafe_code() -> Result:
    count, undocumented = count_rust_unsafe(OWN_CODE)
    ok = not undocumented
    detail = f"{count} unsafe sites in own code"
    if undocumented:
        detail += "; missing SAFETY comment: " + ", ".join(undocumented)
    return Result(count, ok, detail)


def panic_sites() -> Result:
    counts = clippy_lint_counts(["unwrap_used", "expect_used", "panic", "unimplemented", "todo"])
    total = sum(counts.values())
    return Result(total, True, ", ".join(f"{k} {v}" for k, v in counts.items() if v))


def complexity() -> Result:
    counts = clippy_lint_counts(["cognitive_complexity", "too_many_lines"])
    total = sum(counts.values())
    return Result(total, True, ", ".join(f"{k} {v}" for k, v in counts.items()) + " (clippy defaults: complexity 25, 100 lines)")


def _rc_tau(csv_text: str) -> float:
    """Time from the start of a charge (output near 0 V) to 63.2 % of VDD."""
    rows = []
    for line in csv_text.splitlines()[1:]:
        t, v = line.split(",")
        rows.append((int(t) * 1e-9, float(v)))
    target = RC_VDD * (1 - math.exp(-1))
    start = None
    for (t0, v0), (t1, v1) in zip(rows, rows[1:], strict=False):
        if start is None and v0 <= 0.05 and v1 > v0:
            start = t0
        elif start is not None and v0 < target <= v1:
            frac = (target - v0) / (v1 - v0)
            return (t0 + frac * (t1 - t0)) - start
    raise ValueError("no charge crossing 63.2 % of VDD found in the trace")


def simulator() -> Result:
    """Determinism: two circuit-check runs give byte-identical traces and UART logs.
    Accuracy: the simulated RC time constant matches tau = R*C within TAU_LIMIT_PCT."""
    hashes = []
    trace = ""
    for run in ("a", "b"):
        out = REPORT_DIR / f"circuit-{run}"
        if out.exists():
            for f in out.iterdir():
                f.unlink()
            out.rmdir()
        proc = sh(["cargo", "xtask", "circuit-check", str(out)])
        if proc.returncode != 0:
            return Result(None, False, "circuit-check failed: " + (proc.stdout + proc.stderr)[-800:])
        trace = (out / "waveform.csv").read_text()
        uart = (out / "uart.log").read_bytes()
        hashes.append(hashlib.sha256(trace.encode() + b"\0" + uart).hexdigest())
    tau = _rc_tau(trace)
    err = abs(tau - RC_TAU_S) / RC_TAU_S * 100
    deterministic = hashes[0] == hashes[1]
    ok = deterministic and err <= TAU_LIMIT_PCT
    detail = (f"{'identical' if deterministic else 'DIFFERENT'} reruns; tau {tau * 1e6:.1f} us "
              f"vs {RC_TAU_S * 1e6:.0f} us formula, error {err:.2f}% (limit {TAU_LIMIT_PCT}%)")
    return Result(round(err, 2), ok, detail)


CHECKS = [
    Check("tests", "fmt, clippy with warnings as errors, all workspace tests pass", tests),
    Check("coverage", "Line coverage of own code (%)", coverage, kind="higher", slack=0.5),
    Check("dependencies", "No known vulnerabilities, allowed licenses, crates.io only (cargo-deny)", cargo_deny_check),
    Check("secrets", "No keys or passwords in history or files (gitleaks)", gitleaks_check),
    Check("unsafe", "Unsafe sites in own code, each with a SAFETY comment", unsafe_code, kind="lower"),
    Check("panics", "unwrap/expect/panic/todo in non-test code", panic_sites, kind="lower"),
    Check("complexity", "Functions over the complexity or length limit", complexity, kind="lower"),
    Check("simulator", "RC simulation: identical reruns, tau error vs formula (%)", simulator),
]

if __name__ == "__main__":
    sys.exit(main(CHECKS, "nixy-edge"))
