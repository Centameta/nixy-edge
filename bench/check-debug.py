#!/usr/bin/env python3
"""Debugs the simulated node firmware through the MCP server, as a coding agent
would: stops where a reading is sent and reads its value, and gets told where
the firmware was when a line is never reached.

Needs a GDB for ARM: gdb-multiarch on Ubuntu, or the Nix shell's gdb.
"""

import json
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SOURCE = "firmware/stm32-node/src/main.rs"
# Middle of the reference device's sensor range, in hundredths of a degree.
EXPECTED = "temperature_centi_c: 2250"


def line_of(text):
    lines = (ROOT / SOURCE).read_text(encoding="utf-8").splitlines()
    found = [number for number, line in enumerate(lines, 1) if text in line]
    if len(found) != 1:
        sys.exit(f"{text!r} is on lines {found} of {SOURCE}, expected one")
    return found[0]


def main():
    server = subprocess.Popen(
        ["cargo", "xtask", "mcp"],
        cwd=ROOT, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
    )

    def debug(**arguments):
        message = {"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                   "params": {"name": "debug_firmware", "arguments": arguments}}
        print(json.dumps(message), file=server.stdin, flush=True)
        result = json.loads(server.stdout.readline())["result"]
        text = result["content"][0]["text"]
        return text if result["isError"] else json.loads(text)

    sending = line_of("write_line(&message);")
    report = debug(breakpoints=[f"main.rs:{sending}"], expressions=["sequence"], stops=2)
    stops = report["stops"] if isinstance(report, dict) else []
    if len(stops) != 2 or [stop["expressions"]["sequence"] for stop in stops] != ["1", "2"]:
        sys.exit(f"Expected to stop at readings 1 and 2: {report}")
    for stop in stops:
        if (stop["file"], stop["line"]) != (SOURCE, sending):
            sys.exit(f"Stopped at the wrong place: {stop}")
        if EXPECTED not in stop["variables"]["message"]:
            sys.exit(f"The reading is not {EXPECTED}: {stop['variables']['message']}")

    # The sensor works, so the firmware must not start over. Two seconds are many
    # simulated ones.
    report = debug(breakpoints=["stm32_node::reset_later"], seconds=2)
    if not isinstance(report, dict) or report["status"] != "not_reached":
        sys.exit(f"Expected the firmware not to start over: {report}")
    if not report["stopped_at"]["backtrace"]:
        sys.exit(f"The report does not say where the firmware was: {report}")

    for bad in ({"breakpoints": ["nowhere.rs:1"]}, {"breakpoints": ["main.rs:1 if $_shell(\"id\")"]}):
        report = debug(**bad)
        if isinstance(report, dict) and report["status"] != "error":
            sys.exit(f"{bad} was accepted: {report}")

    server.stdin.close()
    if server.wait(timeout=30) != 0:
        sys.exit("The MCP server exited with an error")
    print("Debug bench passed: read two readings at their source line, "
          "reported an unreached line, rejected bad places")


if __name__ == "__main__":
    main()
