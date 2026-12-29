"""Runs inside GDB: stops at the asked places and writes what it finds as JSON.

`cargo xtask debug` passes the request in the environment and prints the report.
"""

import json
import os
import signal
import threading

import gdb

MAX_TEXT = 400
MAX_FRAMES = 8
REQUEST = json.loads(os.environ["NIXY_DEBUG_REQUEST"])


def text(value):
    shown = str(value)
    return shown if len(shown) <= MAX_TEXT else shown[:MAX_TEXT] + "..."


def place(frame):
    position = frame.find_sal()
    file = position.symtab.fullname() if position.symtab else None
    if file and file.startswith(REQUEST["root"] + "/"):
        file = file[len(REQUEST["root"]) + 1:]
    return {"function": frame.name(), "file": file, "line": position.line or None}


def backtrace():
    frames, frame = [], gdb.selected_frame()
    while frame and len(frames) < MAX_FRAMES:
        frames.append(place(frame))
        try:
            frame = frame.older()
        except gdb.error:
            break
    return frames


def variables(frame):
    found = {}
    try:
        block = frame.block()
    except RuntimeError:
        return found
    while block and not block.is_global and not block.is_static:
        for symbol in block:
            if (symbol.is_variable or symbol.is_argument) and symbol.name not in found:
                try:
                    found[symbol.name] = text(symbol.value(frame))
                except (gdb.error, RuntimeError) as error:
                    found[symbol.name] = f"<{error}>"
        if block.function:
            break
        block = block.superblock
    return found


def evaluate(expression):
    try:
        return text(gdb.parse_and_eval(expression))
    except gdb.error as error:
        return f"<{error}>"


def describe():
    frame = gdb.selected_frame()
    registers = [f"r{n}" for n in range(13)] + ["sp", "lr", "pc"]
    return {
        **place(frame),
        "expressions": {e: evaluate(e) for e in REQUEST["expressions"]},
        "variables": variables(frame),
        "backtrace": backtrace(),
        "registers": {r: f"{int(frame.read_register(r)) & 0xffffffff:#010x}" for r in registers},
    }


def run():
    try:
        breakpoints = [gdb.Breakpoint(spec) for spec in REQUEST["breakpoints"]]
    except gdb.error as error:
        return {"status": "error", "error": str(error), "stops": []}
    # GDB accepts places it does not know, in case a library brings them later.
    unknown = [b.location for b in breakpoints if b.pending]
    if unknown:
        return {"status": "error", "error": f"no code at {', '.join(unknown)}", "stops": []}

    events = []
    gdb.events.stop.connect(events.append)
    # GDB cannot be told to give up waiting, so interrupt it as Ctrl-C would.
    timer = threading.Timer(REQUEST["seconds"], os.kill, (os.getpid(), signal.SIGINT))
    timer.daemon = True
    timer.start()
    stops = []
    while len(stops) < REQUEST["stops"]:
        events.clear()
        try:
            gdb.execute("continue", to_string=True)
        except (gdb.error, KeyboardInterrupt) as error:
            return {"status": "error", "error": f"cannot continue: {error}", "stops": stops}
        event = events[-1] if events else None
        if isinstance(event, gdb.BreakpointEvent):
            number = breakpoints.index(event.breakpoints[0])
            stops.append({"breakpoint": REQUEST["breakpoints"][number], **describe()})
            continue
        name = getattr(event, "stop_signal", "unknown")
        return {
            "status": "not_reached" if name == "SIGINT" else "crashed",
            "signal": name,
            "stops": stops,
            "stopped_at": describe(),
        }
    timer.cancel()
    return {"status": "stopped", "stops": stops}


with open(os.environ["NIXY_DEBUG_REPORT"], "w", encoding="utf-8") as report:
    json.dump(run(), report)
