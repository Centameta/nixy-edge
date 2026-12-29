"""Tests for scripts/evidence_pack.py: `python3 -m unittest scripts/test_evidence_pack.py`."""

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from evidence_pack import parse_test_log, trace  # noqa: E402

LOG = """\
     Running unittests src/lib.rs (target/debug/deps/wire_protocol-1)
test tests::golden ... ok
test uart::tests::crlf ... FAILED
     Running tests/robustness.rs (target/debug/deps/robustness-2)
test random_bytes ... ok
test slow_case ... ignored
   Doc-tests wire_protocol
test src/lib.rs - encode (line 10) ... ok
"""


def req(rid, tests):
    return {"id": rid, "type": "req", "title": rid, "tests": tests, "reviewed_by": "none"}


class ParseTestLog(unittest.TestCase):
    def test_names_tests_by_binary(self):
        self.assertEqual(parse_test_log(LOG), {
            "lib::tests::golden": "ok",
            "lib::uart::tests::crlf": "FAILED",
            "robustness::random_bytes": "ok",
            "robustness::slow_case": "ignored",
            "doc::src/lib.rs - encode (line 10)": "ok",
        })


class Trace(unittest.TestCase):
    results = {"lib::a": "ok", "lib::b": "FAILED", "lib::c": "ok"}

    def test_passing_requirement_is_verified(self):
        rows, problems, unlinked = trace({"X-REQ-001": req("X-REQ-001", "lib::a")}, self.results)
        self.assertEqual(rows[0]["status"], "verified")
        self.assertEqual(problems, [])
        self.assertEqual(unlinked, ["lib::b", "lib::c"])

    def test_failed_missing_and_empty_links_are_problems(self):
        records = {
            "X-REQ-001": req("X-REQ-001", "lib::b"),
            "X-REQ-002": req("X-REQ-002", "lib::gone"),
            "X-REQ-003": req("X-REQ-003", ""),
        }
        rows, problems, _ = trace(records, self.results)
        self.assertTrue(all(r["status"] == "NOT VERIFIED" for r in rows))
        self.assertEqual(len(problems), 3)

    def test_hazard_needs_an_existing_mitigation(self):
        records = {
            "X-HAZ-001": {"type": "hazard", "title": "h", "mitigated_by": ["X-REQ-009"]},
            "X-HAZ-002": {"type": "hazard", "title": "h", "mitigated_by": []},
        }
        rows, problems, _ = trace(records, {})
        self.assertEqual([r["status"] for r in rows], ["linked", "UNHANDLED"])
        self.assertEqual(len(problems), 2)


if __name__ == "__main__":
    unittest.main()
