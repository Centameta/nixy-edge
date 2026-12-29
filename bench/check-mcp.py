#!/usr/bin/env python3
"""Runs the slice through the MCP server, as a coding agent would, and requires
all eight checks, the run log, the bus trace and the JUnit file to come back.

Usage: bench/check-mcp.py [device name]
NIXY_AGENT and NIXY_TASK name the agent and task, as for `cargo xtask slice`.
"""

import json
import os
import subprocess
import sys
import time
from itertools import count
from pathlib import Path
from xml.etree import ElementTree

ROOT = Path(__file__).resolve().parent.parent
TIME_LIMIT_S = 30 * 60
ids = count(1)


def request(server, method, params):
    message = {"jsonrpc": "2.0", "id": next(ids), "method": method, "params": params}
    print(json.dumps(message), file=server.stdin, flush=True)
    line = server.stdout.readline()
    if not line:
        sys.exit("The MCP server closed the connection")
    response = json.loads(line)
    if response.get("id") != message["id"] or "result" not in response:
        sys.exit(f"{method} failed: {response}")
    return response["result"]


def call(server, tool, **arguments):
    result = request(server, "tools/call", {"name": tool, "arguments": arguments})
    text = result["content"][0]["text"]
    if result["isError"]:
        sys.exit(f"{tool} failed: {text}")
    return json.loads(text)


def main():
    agent = os.environ.get("NIXY_AGENT", "check-mcp")
    task = os.environ.get("NIXY_TASK", "bench")
    arguments = {"device": sys.argv[1]} if len(sys.argv) > 1 else {}
    server = subprocess.Popen(
        ["cargo", "xtask", "mcp"],
        cwd=ROOT, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
    )
    request(server, "initialize", {
        "protocolVersion": "2025-11-25",
        "capabilities": {},
        "clientInfo": {"name": agent, "version": "0"},
    })
    print('{"jsonrpc": "2.0", "method": "notifications/initialized"}', file=server.stdin, flush=True)

    run_id = call(server, "run_slice", task=task, **arguments)["run_id"]
    print(f"Started run {run_id}", flush=True)
    deadline = time.monotonic() + TIME_LIMIT_S
    shown = 0
    while True:
        run = call(server, "get_run", run_id=run_id, wait_seconds=10)
        for step in run["run_log"][shown:]:
            print(f"[{step['step']}] {step['result']} {step['duration_ms'] / 1000:.1f} s  {step['command']}", flush=True)
        shown = len(run["run_log"])
        if run["status"] != "running":
            break
        if time.monotonic() > deadline:
            sys.exit(f"Run {run_id} did not end in time")

    print(run.get("summary", "The run ended without a result"))
    if run["status"] != "pass":
        print(run["output_tail"])
        sys.exit(f"Run {run_id}: {run['status']}")
    not_passed = [check for check in run["checks"] if check["status"] != "pass"]
    if len(run["checks"]) != 8 or not_passed:
        sys.exit(f"Expected eight passing checks, got {not_passed}")
    if any(step["actor"] != {"agent": agent, "task": task} for step in run["run_log"]):
        sys.exit("A run log step does not name this agent and task")
    directory = Path(run["directory"])
    cases = ElementTree.parse(directory / "junit.xml").findall("testsuite/testcase")
    if len(cases) != 8 or any(case.find("system-out") is None for case in cases):
        sys.exit("junit.xml does not show eight passing checks")
    trace = (directory / "bus-trace/trace.jsonl").read_text(encoding="utf-8")
    if trace.count("TELEMETRY") != 4 or trace.count("APPLIED") != 1:
        sys.exit(f"The bus trace does not show four readings and one new configuration: {trace}")
    last = run["run_log"][-2]
    if "passed" not in call(server, "read_log", run_id=run_id, step=last["step"])["tail"]:
        sys.exit(f"The log of step {last['step']} does not show its result")

    server.stdin.close()
    if server.wait(timeout=30) != 0:
        sys.exit("The MCP server exited with an error")
    print(f"MCP bench passed: run {run_id}, 8 of 8 checks, {shown} run log steps returned")


if __name__ == "__main__":
    main()
