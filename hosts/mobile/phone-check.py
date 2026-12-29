#!/usr/bin/env python3
"""Runs the mobile gateway inside Termux on an Android device and checks it
against the gateway, fleet server and simulated node on this computer.

The device is the one adb reaches: an emulator, or a phone. It needs Termux.
Results and logs go to target/phone-runs/<run ID>/.
"""

import argparse
import json
import os
import re
import subprocess
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent.parent
INBOX = "/data/local/tmp/nixy"
OUTBOX = "/sdcard/nixy"
NODE = [1] * 16
ROUTER_PORT = 17447
PHONE_API = "http://127.0.0.1:18083"
CHROME_PORT = 18084


class Failed(Exception):
    """A check did not hold."""


def wait_for(what, seconds, probe):
    """Return the first true value of `probe` within `seconds`."""
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        value = probe()
        if value:
            return value
        time.sleep(0.5)
    raise Failed(f"no {what} within {seconds} s")


def http(url, payload=None):
    """The JSON at `url`, or None while nothing answers there."""
    data = None if payload is None else json.dumps(payload).encode()
    request = urllib.request.Request(
        url, data=data, headers={"Content-Type": "application/json"}
    )
    try:
        with urllib.request.urlopen(request, timeout=5) as response:
            body = response.read()
    except urllib.error.HTTPError as error:
        raise Failed(f"{url} answered {error.code}: {error.read().decode()}") from error
    except OSError:
        return None
    return json.loads(body) if body else {}


class Device:
    """The Android device, over adb."""

    def __init__(self):
        # Later than any ID that an earlier run left on the device.
        self.commands = int(time.time())

    def adb(self, *args, check=True, timeout=60):
        result = subprocess.run(
            ["adb", *args], capture_output=True, text=True, timeout=timeout
        )
        if check and result.returncode:
            raise Failed(f"adb {' '.join(args)}: {result.stdout}{result.stderr}")
        return result.stdout.strip()

    def shell(self, command, check=True):
        return self.adb("shell", command, check=check)

    def send(self, verb):
        self.commands += 1
        self.shell(
            f"echo '{self.commands} {verb}' > {INBOX}/command.new"
            f" && mv {INBOX}/command.new {INBOX}/command"
        )

    def ask(self, verb, seconds=60):
        """Have agent.sh do `verb`; return whether it worked and its output."""
        self.send(verb)
        answer = wait_for(
            f"answer to {verb!r}",
            seconds,
            lambda: next(
                (
                    parts
                    for parts in [self.shell(f"cat {OUTBOX}/answer", check=False).split()]
                    if parts and parts[0] == str(self.commands)
                ),
                None,
            ),
        )
        return answer[1] == "0", self.shell(f"cat {OUTBOX}/output", check=False)

    def must(self, verb):
        worked, output = self.ask(verb)
        if not worked:
            raise Failed(f"{verb} on the device failed: {output}")
        return output

    def quit_agent(self):
        """Stop the agent and its gateway, if they run."""
        if self.shell(f"ls {OUTBOX}/agent", check=False):
            self.send("quit")
            time.sleep(3)

    def termux_focused(self):
        """Whether Termux's window has the keyboard focus."""
        windows = self.shell(
            "dumpsys window | grep -E 'mCurrentFocus|mFocusedApp'", check=False
        )
        return "com.termux/" in windows

    def start_agent(self):
        """Type the agent's command into Termux, as a person would."""
        self.shell("input keyevent KEYCODE_WAKEUP; wm dismiss-keyguard")
        self.shell("am start -W -n com.termux/.app.TermuxActivity")

        def started():
            # Termux unpacks its files the first time it opens. Until its
            # window has the focus, keystrokes go to whatever is in front
            # instead: the launcher opens its search app and keeps the focus,
            # so the command never reaches Termux. Bring Termux forward again
            # before typing whenever it lost the focus.
            if not self.termux_focused():
                self.shell("am start -W -n com.termux/.app.TermuxActivity", check=False)
                time.sleep(1)
                if not self.termux_focused():
                    return False
            self.shell(f"input text 'bash%s{INBOX}/agent.sh' && input keyevent KEYCODE_ENTER")
            time.sleep(5)
            return self.shell(f"cat {OUTBOX}/agent", check=False) == "ready"

        try:
            wait_for("answer from Termux", 240, started)
        except Failed as error:
            focus = self.shell("dumpsys window | grep mCurrentFocus", check=False).strip()
            raise Failed(f"{error} (focus: {focus or 'none'})") from None


class Bench:
    """The programs on this computer."""

    def __init__(self, run_dir, listen, router=None):
        self.dir = run_dir
        self.running = {}
        endpoints = [f"tcp/{host}:{ROUTER_PORT}" for host in listen]
        self.router = self.config("router", "listen", endpoints)
        connect = [f"tcp/{router}:{ROUTER_PORT}"] if router else endpoints[:1]
        self.client = self.config("client", "connect", connect)
        self.fleet = None

    def config(self, mode, role, endpoints):
        path = self.dir / f"{mode}.json5"
        path.write_text(json.dumps({
            "mode": mode,
            role: {"endpoints": endpoints},
            "scouting": {"multicast": {"enabled": False}},
        }, indent=2) + "\n")
        return path

    def start(self, name, config, *args, **env):
        log = (self.dir / f"{name}.log").open("a")
        self.running[name] = subprocess.Popen(
            [ROOT / "target/debug" / name, *args],
            env={**os.environ, "ZENOH_CONFIG": str(config), **env},
            stdout=log, stderr=log,
        )

    def stop(self, name):
        process = self.running.pop(name, None)
        if process:
            process.kill()
            process.wait()

    def stop_all(self):
        for name in list(self.running):
            self.stop(name)

    def log(self, name):
        return (self.dir / f"{name}.log").read_text()

    def start_fleet(self):
        marker = "Fleet HTTP API listening on "
        path = self.dir / "fleet-server.log"
        seen = path.read_text().count(marker) if path.exists() else 0
        self.start("fleet-server", self.client, "--db", self.dir / "fleet.db", "127.0.0.1:0")
        wait_for("fleet server", 20, lambda: self.log("fleet-server").count(marker) > seen)
        self.fleet = "http://" + self.log("fleet-server").rsplit(marker, 1)[1].split()[0]

    def start_node(self, prefix):
        # A new prefix per start keeps record IDs unique. The interval keeps
        # the run under the 128 readings that GET /readings returns.
        self.start(
            "node-sim", self.client, NIXY_RECORD_PREFIX=str(prefix), NIXY_INTERVAL_MS="1000"
        )


def status():
    return http(f"{PHONE_API}/api/status")


def phone_status(what, seconds, holds):
    """The phone's status once `holds` is true of it."""
    return wait_for(what, seconds, lambda: next(
        (now for now in [status()] if now and holds(now)), None
    ))


class Check:
    """The checks, in the order they run."""

    def __init__(self, device, bench, options):
        self.device, self.bench, self.options = device, bench, options

    def install(self):
        """The package arrives intact and starts inside Termux"""
        device = self.device
        device.quit_agent()
        device.shell(f"rm -rf {INBOX} {OUTBOX}; mkdir -p {INBOX} {OUTBOX}")
        device.adb("push", str(self.options.package), f"{INBOX}/package")
        device.adb("push", str(ROOT / "hosts/mobile/agent.sh"), f"{INBOX}/agent.sh")
        config = self.bench.dir / "client.json5"
        text = json.loads(config.read_text())
        text["connect"]["endpoints"] = [f"tcp/{self.options.pi or self.options.computer}:{ROUTER_PORT}"]
        phone_config = self.bench.dir / "phone.json5"
        phone_config.write_text(json.dumps(text, indent=2) + "\n")
        device.adb("push", str(phone_config), f"{INBOX}/client.json5")
        device.shell(f"echo > {INBOX}/command; chmod -R a+rX {INBOX}")
        for permission in ("READ", "WRITE"):
            device.shell(f"pm grant com.termux android.permission.{permission}_EXTERNAL_STORAGE")
        device.adb("forward", "tcp:18083", "tcp:8083")
        device.start_agent()
        device.must("install")
        device.must("start")
        if self.options.wake_lock:
            device.must("wake-lock")
        phone_status("answer from the gateway", 60, lambda now: True)
        return device.must("usage")

    def readings(self):
        """Readings reach the phone and are stored once"""
        self.bench.start_node(1)
        now = phone_status("5 uploaded readings", 60, lambda now: now["uploaded"] >= 5)
        self.one_row_each()
        log = self.bench.log("fleet-server")
        if "outcome=duplicate" not in log:
            raise Failed("the fleet server never saw a record from both receivers")
        return f"{now['uploaded']} uploaded, {log.count('outcome=duplicate')} seen twice"

    def one_row_each(self):
        rows = [tuple(row["record"]) for row in http(f"{self.bench.fleet}/readings")]
        if len(rows) != len(set(rows)):
            raise Failed(f"{len(rows) - len(set(rows))} duplicate rows in /readings")
        return rows

    def web_app(self):
        """The web app opens in Chrome"""
        device = self.device
        if self.options.emulator:
            # A new emulator shows Chrome's welcome screens instead of the page.
            # Chrome reads this file only when it is the app being debugged.
            flags = "chrome --disable-fre --no-first-run --no-default-browser-check"
            device.shell(f"echo '{flags}' > /data/local/tmp/chrome-command-line")
            device.shell("am set-debug-app --persistent com.android.chrome")
            device.shell("am force-stop com.android.chrome")
        device.shell(
            "am start -a android.intent.action.VIEW -d http://127.0.0.1:8083/ com.android.chrome"
        )
        device.adb("forward", f"tcp:{CHROME_PORT}", "localabstract:chrome_devtools_remote")

        def title():
            pages = http(f"http://127.0.0.1:{CHROME_PORT}/json") or []
            return any(page["title"] == "Nixy Mobile Gateway" for page in pages)

        try:
            wait_for("page titled 'Nixy Mobile Gateway' in Chrome", 60, title)
            time.sleep(3)
        except Failed as error:
            raise Failed(f"{error}; on the screen: {self.screen()}") from None
        finally:
            self.screenshot("web-app")
        return "see web-app.png"

    def screen(self):
        """The app in front and the texts it shows, for a log without pictures."""
        focus = self.device.shell("dumpsys window | grep mCurrentFocus", check=False)
        self.device.shell("uiautomator dump /sdcard/nixy-screen.xml", check=False)
        layout = self.device.shell("cat /sdcard/nixy-screen.xml", check=False)
        texts = re.findall(r' (?:text|content-desc)="([^"]+)"', layout)
        return f"{focus.strip()} {texts[:30]}"

    def screenshot(self, name):
        with (self.bench.dir / f"{name}.png").open("wb") as image:
            subprocess.run(["adb", "exec-out", "screencap", "-p"], stdout=image, check=False)

    def restart(self):
        """Unsent readings survive a server outage and a killed gateway"""
        bench, device = self.bench, self.device
        bench.stop("fleet-server")
        phone_status("3 pending readings", 60, lambda now: now["pending"] >= 3)
        bench.stop("node-sim")
        time.sleep(3)
        before = status()
        device.must("kill")
        device.must("start")
        after = phone_status("answer after the restart", 60, lambda now: True)
        for count in ("pending", "uploaded"):
            if after[count] != before[count]:
                raise Failed(f"{count} went from {before[count]} to {after[count]}")
        bench.start_fleet()
        phone_status("empty queue", 90, lambda now: now["pending"] == 0)
        rows = self.one_row_each()
        if len(rows) != before["history"]:
            raise Failed(f"the phone has {before['history']} records, the server {len(rows)}")
        return f"{before['pending']} pending kept and sent, {len(rows)} rows, no duplicates"

    def airplane_mode(self):
        """The phone reconnects by itself after airplane mode"""
        bench, device = self.bench, self.device
        bench.start_node(2)
        start = status()["history"]
        phone_status("new reading", 60, lambda now: now["history"] > start)
        # The device ends airplane mode by itself, because adb may go down too.
        mode = "cmd connectivity airplane-mode"
        device.shell(f"nohup sh -c '{mode} enable; sleep 20; {mode} disable' >/dev/null 2>&1 &")
        time.sleep(10)
        # Over USB and on the emulator adb stays up.
        seen = device.shell("settings get global airplane_mode_on", check=False)
        offline = status()
        time.sleep(12)
        device.adb("wait-for-device")
        device.adb("forward", "tcp:18083", "tcp:8083")
        began = time.monotonic()
        base = (offline or status())["history"]
        phone_status("new reading after airplane mode", 180, lambda now: now["history"] > base)
        waited = time.monotonic() - began
        if seen != "1":
            raise Failed(f"airplane mode did not turn on (setting: {seen!r})")
        if not offline:
            raise Failed("the phone's own page stopped answering in airplane mode")
        phone_status("empty queue", 90, lambda now: now["pending"] == 0)
        return f"receiving again {waited:.0f} s after airplane mode ended"

    def config_conflict(self):
        """An interval request that is out of date is refused, a new one applied"""
        bench = self.bench

        def cloud(revision, interval):
            http(f"{bench.fleet}/config",
                 {"node": NODE, "revision": revision, "interval_ms": interval})

        def ask():
            return http(f"{PHONE_API}/api/config/request", {"node": NODE, "interval_ms": 900})

        def requests():
            nodes = (http(f"{PHONE_API}/api/config") or {"nodes": []})["nodes"]
            return {row["revision"]: row["state"] for node in nodes for row in node["requests"]}

        def phone_has(revision):
            nodes = (http(f"{PHONE_API}/api/config") or {"nodes": []})["nodes"]
            return any((node["applied"] or {}).get("revision") == revision for node in nodes)

        cloud(2, 1100)
        wait_for("revision 2 on the phone", 60, lambda: phone_has(2))
        bench.stop("fleet-server")
        stale = ask()["revision"]
        # Take the phone's gateway down, so that the server moves on first.
        self.device.must("kill")
        bench.start_fleet()
        cloud(4, 1000)
        self.device.must("start")
        wait_for("refusal of the old request", 90, lambda: requests().get(stale) == "rejected_stale")
        fresh = ask()["revision"]
        wait_for("new interval on the phone", 90, lambda: phone_has(fresh))
        return f"revision {stale} refused, revision {fresh} applied"

    def background(self):
        """What Android does with the gateway in the background (measured)"""
        device = self.device
        device.shell("input keyevent KEYCODE_HOME; input keyevent KEYCODE_SLEEP")
        device.shell("dumpsys battery unplug")
        idle = device.shell("dumpsys deviceidle force-idle", check=False)
        before = status()
        time.sleep(self.options.background_s)
        during = status()
        device.shell("dumpsys deviceidle unforce; dumpsys battery reset")
        device.shell("input keyevent KEYCODE_WAKEUP; wm dismiss-keyguard")
        alive, _ = device.ask("alive", 120)
        received = during["history"] - before["history"] if before and during else 0
        note = (
            f"{self.options.background_s} s in Doze ({idle.splitlines()[-1] if idle else '?'}): "
            f"{received} readings received, gateway {'still running' if alive else 'killed'}"
        )
        if not alive:
            device.must("start")
        base = phone_status("answer after Doze", 120, lambda now: True)["history"]
        phone_status("new reading after Doze", 180, lambda now: now["history"] > base)
        phone_status("empty queue", 90, lambda now: now["pending"] == 0)
        self.one_row_each()
        return note

    def battery(self):
        """Battery used with the gateway running and the screen off (measured)"""
        device = self.device

        def reading():
            pairs = (line.split(":", 1) for line in
                     device.shell("dumpsys battery").splitlines() if ":" in line)
            return {name.strip(): value.strip() for name, value in pairs}

        before = reading()
        if any(before.get(f"{source} powered") == "true" for source in ("AC", "USB", "Wireless")):
            raise Failed("the phone is charging: unplug it and connect adb over Wi-Fi")
        device.shell("input keyevent KEYCODE_SLEEP")
        time.sleep(self.options.battery_min * 60)
        after = reading()
        alive, usage = device.ask("usage", 120)
        used = (int(before["Charge counter"]) - int(after["Charge counter"])) / 1000
        return (
            f"{self.options.battery_min} min: {before['level']} % to {after['level']} %, "
            f"{used:.0f} mAh, {int(after['temperature']) / 10} °C, "
            f"gateway {usage if alive else 'killed'}"
        )

    def order(self):
        steps = [self.install, self.readings, self.web_app, self.restart,
                 self.airplane_mode, self.config_conflict, self.background]
        if self.options.battery_min:
            # adb runs over Wi-Fi then, and would not survive airplane mode.
            steps.remove(self.airplane_mode)
            steps.append(self.battery)
        return steps


def describe(device):
    names = {
        "Model": "ro.product.model",
        "Android": "ro.build.version.release",
        "Build": "ro.build.display.id",
        "Processor": "ro.product.cpu.abi",
    }
    lines = [f"{name}: {device.shell(f'getprop {prop}')}" for name, prop in names.items()]
    termux = device.shell("dumpsys package com.termux | grep -m1 versionName", check=False)
    return [*lines, f"Termux: {termux.strip() or 'not installed'}"]


def report(run_dir, facts, results, emulator):
    where = "an Android emulator, not a phone" if emulator else "a physical phone"
    lines = [f"## Mobile gateway in Termux on {where}", "", *(f"- {fact}" for fact in facts), ""]
    lines += ["| Check | Result | Details |", "| --- | --- | --- |"]
    for name, result, details in results:
        lines.append(f"| {name} | {result} | {' '.join(details.split())} |".replace("\\", ""))
    (run_dir / "report.md").write_text("\n".join(lines) + "\n")


def options():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawTextHelpFormatter)
    parser.add_argument("--package", type=Path, required=True,
                        help="unpacked phone build, target/phone/<abi>")
    parser.add_argument("--computer", default="10.0.2.2",
                        help="this computer's address on the phone's network\n"
                             "(default: how an emulator reaches its host)")
    parser.add_argument("--termux", type=Path, help="Termux APK to install first")
    parser.add_argument("--pi",
                        help="address of a Raspberry Pi that runs the gateway, instead of\n"
                             "starting one here")
    parser.add_argument("--wake-lock", action="store_true",
                        help="have Termux ask Android to keep the processor awake")
    parser.add_argument("--battery-min", type=int, default=0,
                        help="also measure the battery for this many minutes; the phone\n"
                             "must be unplugged, with adb over Wi-Fi. Skips airplane mode")
    parser.add_argument("--background-s", type=int, default=60,
                        help="seconds to spend in Doze (default 60)")
    return parser.parse_args()


def main():
    given = options()
    if not (ROOT / "apps/dashboard/dist/index.html").is_file():
        sys.exit("Build the dashboard first: (cd apps/dashboard && trunk build --locked)")
    device = Device()
    emulator = given.emulator = "1" in (
        device.shell("getprop ro.kernel.qemu"), device.shell("getprop ro.boot.qemu"))
    run_dir = ROOT / "target/phone-runs" / time.strftime("%Y%m%dT%H%M%S", time.gmtime())
    run_dir.mkdir(parents=True)
    subprocess.run(["cargo", "build", "--locked", "--bins"], cwd=ROOT, check=True)

    listen = ["127.0.0.1"]
    if given.computer not in ("10.0.2.2", "127.0.0.1"):
        listen.append(given.computer)
    bench = Bench(run_dir, listen, given.pi)
    if given.termux:
        device.adb("install", "-r", "-g", str(given.termux), timeout=180)
    settings = f"Wake lock: {'on' if given.wake_lock else 'off'}, gateway on: " + (
        "the Pi" if given.pi else "this computer")
    facts = [*describe(device), settings, *(given.package / "BUILD").read_text().splitlines()]
    print("\n".join(facts), flush=True)

    results = []
    check = Check(device, bench, given)
    steps = check.order()
    try:
        if not given.pi:
            bench.start("edge-gateway", bench.router, "--spool", run_dir / "pi.db")
            time.sleep(1)
        bench.start_fleet()
        for step in steps:
            name = step.__doc__
            try:
                details, result = step(), "pass"
            except (Failed, subprocess.SubprocessError) as error:
                details, result = str(error), "FAIL"
                check.screenshot("failure")
            results.append((name, result, details))
            print(f"[{result}] {name}: {details}", flush=True)
            # Nothing else can work without these. The others are independent.
            if result == "FAIL" and step in (check.install, check.readings):
                break
    finally:
        bench.stop_all()
        for name in ("gateway.log", "output"):
            device.adb("pull", f"{OUTBOX}/{name}", str(run_dir / f"phone-{name}"), check=False)
        device.quit_agent()
        report(run_dir, facts, results, emulator)
    print(f"Report: {run_dir / 'report.md'}")
    if len(results) < len(steps) or any(result == "FAIL" for _, result, _ in results):
        sys.exit("Phone check failed")
    print(f"Phone check passed: {len(results)} checks")


if __name__ == "__main__":
    main()
