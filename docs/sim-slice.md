# S1: the simulated slice

S1 proves the platform workflow with one thin chain that runs entirely in
simulation:

```text
simulated sensor node -> gateway -> fleet server -> dashboard
```

One agent, using only this repository, rebuilds the chain from scratch with one
command. Every injected fault shows on the dashboard as detected, and the run
log shows no human step. The M1 and M2 milestones in
[the architecture guide](architecture.md#milestones) keep their names and
scope.

S1 proves logic and workflow. It does not prove radio behaviour, timing
jitter, power draw, sensor accuracy, or that a physical device works.

## Run the slice

```sh
NIXY_AGENT=<profile> NIXY_TASK=<card> cargo xtask slice --clean
```

From the device description, this builds the firmware, generates the LabWired
manifest, builds and starts the chain, injects every fault type, runs the
checks, and stops everything again. It stops at the first failing step and then
exits non-zero. Checks that were not run do not fail it.

- `--device <device.yaml>` runs another device. The default is
  `devices/stm32-bme280/device.yaml`.
- `--clean` first discards the build output of the chain's own packages.
  Pinned third-party dependencies and LabWired keep theirs. Without `--clean`,
  check 7 is reported as `not_run`.
- `NIXY_AGENT` and `NIXY_TASK` name the agent profile and task in the
  [run log](#run-log). Without both, the log names `xtask-slice` or
  `unassigned`, and check 8 is reported as `not_run`. The log records what the
  caller sets; it cannot prove who the caller is.

It needs the [development environment](development.md) plus `python3` and
Chrome or Chromium, and TCP ports 17447 and 17448 must be free. With
dependencies built it takes about a minute at a 1 s reporting interval, and
longer at a slower one. The first run on a fresh clone takes several minutes.

Each run writes `target/slice-runs/<run_id>/`:

| File | Content |
| --- | --- |
| `result.json` | Device, commit, and `pass`, `fail` or `not_run` for each check, with its evidence. |
| `run.jsonl` | The [run log](#run-log). |
| `<step>-<name>.log` | Output of each step. |
| `device/` | The firmware, manifest and description that `device-build` wrote. |

### Add a device

1. Copy `devices/stm32-bme280/` to `devices/<name>/` and edit `device.yaml`.
   Give it its own `name` and `node_id`. The chip and wiring must be a
   [supported target](#supported-targets).
2. Choose `reporting.interval_ms` from 200 to 3000. The bench time limits do
   not fit other intervals. The simulated sensor reads the middle of
   `sensor.valid_range`, and the firmware sends only -40 to 85 °C.
3. Run the slice with it:

   ```sh
   NIXY_AGENT=<profile> NIXY_TASK=<card> cargo xtask slice --clean --device devices/<name>/device.yaml
   ```

Nothing else changes: the firmware, manifests, detection limits and checks all
come from the description.

### Swap a sensor

```sh
cargo xtask swap-sensor --sensor bmp280
```

This builds the device's firmware once, runs that same file with the device's
own sensor and with the new one, and compares the readings at five temperatures
across `sensor.valid_range`. It takes seconds, because it needs no gateway and
does not wait for real time.

- `--i2c-address 0x76` puts the new part at another address.
- `--device <device.yaml>` swaps the sensor of another device.

| Verdict | Meaning | Exit |
| --- | --- | --- |
| Same | Every reading is within 0.05 °C of the original. | 0 |
| Different | Some readings are further apart or missing. | non-zero |
| Unreadable | The firmware gets nothing from the new part. | non-zero |

The table it prints and the raw readings are kept in `target/swap-runs/<id>/`.
The comparison covers the bus address, chip ID, calibration and conversion.
LabWired's sensor models are exact, so it says nothing about a real part's
accuracy, noise or timing.

To take the new part through the whole slice, give it a device description.
[`devices/stm32-bmp280`](../devices/stm32-bmp280/device.yaml) is the reference
node with a BMP280.

### Swap a circuit part

Change a resistor or capacitor in the RC reference circuit and compare the
voltage that the same firmware then sees:

```sh
cargo xtask swap-part --part R1 --value 10.5k
```

This is LabWired's RC example, which `cargo xtask circuit-check` also runs, not
the sensor node: an STM32F401 drives `R1` (10k) and `C1` (100n) and measures how
fast the voltage rises. The command runs both circuits, about 48 ms of simulated
time each, and prints the largest voltage difference and the time constants that
the firmware measured. It passes when the difference stays within `--tolerance`
(default 0.1 V) and the firmware still accepts the curve. Both waveforms and
`result.json` stay in `target/swap-runs/<run_id>/`.

The parts are ideal models. Temperature, ageing and leakage are not simulated.

### Debug the firmware

Stop the simulated firmware at a source line and read its variables, without a
board:

```sh
cargo xtask debug --break main.rs:224 --print sequence --print reading.temperature
```

The command prints a JSON report and keeps it in `target/debug-runs/<run_id>/`.
Each stop has the place, the asked expressions, all local variables, the
backtrace, and the registers. `--break` and `--print` can be repeated.

| `status` | Meaning |
| --- | --- |
| `stopped` | The firmware stopped as often as `--stops` asked (default 1). |
| `not_reached` | It did not within `--seconds` (default 20). `stopped_at` says where it was. |
| `crashed` | The processor faulted. `stopped_at` says where. |
| `error` | A place does not exist, or GDB could not continue. |

Without `--break`, the command prints how to connect a GDB of your own.

The sensor reads the middle of its range. No gateway is connected, so the
firmware receives no `CONFIG` line. The node's own code is compiled without
optimisation, because GDB would otherwise show some variables before their new
value is stored. So this finds mistakes in the program's logic, not those that
only appear in the optimised build that the slice runs.

### On pull requests

CI runs the slice for the reference device on every pull request that changes
more than Markdown. The `slice` job's result, with the eight checks and the run
log, is posted as one comment that each push updates. After a failure the
comment ends with the failed step's output. The CI run linked in the comment
has the whole run directory as the `slice-run` artifact.

Pull requests from forks and Dependabot get no comment, because their token is
read-only; the job summary shows the same report.

`cargo xtask slice-report [run ID]` prints the report for a local run, by
default the latest.

LabWired's GitHub Action also keeps one updated comment per pull request. This
one shares no code with it and uploads nothing outside GitHub.

The comment also compares the run with the latest one of `main`: checks and
steps that changed, and what the firmware does differently on its buses. For
example, a firmware that reads the sensor once more shows the added transfer.

### Bus trace and JUnit file

Each slice runs the firmware on its own through a fixed scenario: two readings,
a `CONFIG` line that halves the interval, and two more. It writes what the
firmware did into `target/slice-runs/<run_id>/bus-trace/`:

- `trace.jsonl` has one line for each sensor transfer and each line on the UART,
  with its simulated time in microseconds.
- `trace.vcd` has the same bytes for a waveform viewer such as GTKWave. Bytes
  that LabWired moves in the same cycle are drawn a nanosecond apart.

Time is simulated, so the same firmware always gives the same trace. LabWired
does not record bytes that the UART receives, so the `CONFIG` line itself is
missing; the firmware's `APPLIED` answer is there.

`junit.xml` in the run directory has the eight checks for tools that read JUnit.
To compare two runs yourself:

```sh
cargo xtask slice-report --baseline target/slice-runs/<older run ID>
```

## Connect a coding agent

`cargo xtask mcp` is a [Model Context Protocol](https://modelcontextprotocol.io)
server over stdio. It lets a coding agent run the slice and read the result and
the run log back. It runs on your machine and needs what the slice needs.

| Client | Setup |
| --- | --- |
| Claude Code | None: it reads [`.mcp.json`](../.mcp.json) and asks once for approval. |
| Cursor | None: it reads [`.cursor/mcp.json`](../.cursor/mcp.json). Enable the server in its MCP settings. |
| Codex | `codex mcp add nixy-edge -- cargo run --locked --manifest-path <checkout>/Cargo.toml --package xtask -- mcp` |
| Other clients | Run the Codex command after `--` as a stdio server. |

| Tool | Does |
| --- | --- |
| `list_devices` | Lists the devices under `devices/` and whether each is valid. |
| `run_slice` | Starts a slice and returns its `run_id` at once. `task` is required; `agent` defaults to the client's name. It is a `--clean` run unless `clean` is `false`. |
| `get_run` | Returns the status, the eight checks and the run log. `wait_seconds` waits up to 50 s for the run to end. |
| `read_log` | Returns the end of one step's output. |
| `debug_firmware` | [Stops the node firmware](#debug-the-firmware) at source lines and returns the variables there. The first call builds the firmware, which can take a minute. |

A run's status is `running`, `pass`, `fail`, or `stopped` when it ended without
a result. One slice runs at a time on a checkout, whoever starts it. Closing the
client does not stop a run.

`python3 bench/check-mcp.py [device name]` runs the slice through the server
and requires eight passing checks and the full run log. CI runs it.

The start, inspect and verify pattern follows LabWired's own MCP server, which
runs firmware on a virtual board through its CLI or hosted service. This server
runs the whole nixy-edge chain instead, and shares no code with it.

## Status against the milestone checks

`pass` means a repeatable command in this repository proves the check.
`cargo xtask slice` reports the same eight checks in `result.json`.

| # | Check | Status | Evidence and gap |
| --- | --- | --- | --- |
| 1 | A node is defined from a device description and its firmware builds. | pass | `cargo xtask firmware-check --device devices/stm32-bme280/device.yaml` validates the [device description](#device-description-v0) and builds the firmware from it. |
| 2 | The node runs in simulation and produces readings. | pass | `bash bench/check-sim-link.sh` runs the firmware in LabWired at real-time speed; `cargo xtask firmware-check` checks its exact frames. |
| 3 | The gateway receives node data over the simulated link. | pass | `bash bench/check-sim-link.sh`: firmware UART output reaches the gateway field link and `/readings`, and `POST /config` reaches the firmware. |
| 4 | The server receives data from the gateway and stores it. | pass | `bash bench/check.sh --dashboard` and `bash bench/check-field-link.sh` read committed records back from a SQLite `--db`. |
| 5 | The dashboard shows live readings from the stored data. | pass | `bash bench/check-faults.sh` renders the dashboard in a headless browser and finds the temperature it shows in `/readings`; `bash bench/check-dashboard.sh` checks the exact value from a fixture. |
| 6 | Each injected fault type appears on the dashboard as a detected fault. | pass | `bash bench/check-faults.sh` [injects](#fault-scenarios) all four types; each fault ID appears once in `/faults` and once on the rendered dashboard, with no extras. `check-sim-link.sh` requires a clean run to report none. |
| 7 | One command rebuilds the whole chain from scratch and the checks above pass again. | pass | `cargo xtask slice --clean`, also run by CI through `bench/check-mcp.py`. |
| 8 | No human step was needed; the run log shows which agent did each step. | pass | `cargo xtask slice` writes and validates the [run log](#run-log). An agent given only the S1-13 card and these docs added [`cold-storage-bme280`](../devices/cold-storage-bme280/device.yaml) and passed the slice with it on the first run. |

The fault types are a dropped message, an out-of-range reading, a node that
goes silent, and a delayed message.

When S1 started, at `8c133da5`, M2-1 to M2-11 were merged and M2-12 (docs
close-out) was open. The hardware cards M2-13 to M2-16 were held until S1 closed.

## Owner decisions (2026-12-27)

- The milestone is called S1, the simulated slice.
- Keep the UART line field link and the Zenoh uplink.
- Keep `fleet-server` (HTTP, SQLite) and the Leptos/WASM dashboard.
- Use LabWired's modeled BME280 and analog engine. Do not write a new solver.
- The device description is a thin nixy-edge file that points at LabWired
  chip and system manifests.
- "Target as configuration" needs one working target plus a clear rejection of
  unsupported ones.
- Detect a delayed message from the reporting interval, without changing the
  wire protocol.
- The [Live Preview](playground.md) stays separate and read-only.

## Device description v0

A device lives at `devices/<name>/device.yaml`. It points at LabWired
manifests and firmware crates instead of copying them. Validate one with:

```sh
cargo xtask device-check devices/stm32-bme280/device.yaml
```

The command prints a summary, or exits non-zero with an error that names the
field. Every field is required and unknown fields are rejected.

| Field | Meaning |
| --- | --- |
| `schema_version` | Format version, `0`. |
| `name` | Device name: `a-z`, `0-9` and `-`. |
| `node_id` | 16-byte node ID as 32 hex digits. Quote it so YAML keeps it a string. |
| `target.chip` | LabWired chip manifest, relative to the repository root. |
| `firmware.crate`, `firmware.features` | Workspace package and the Cargo features to build it with. |
| `sensor.model` | `bme280` or `bmp280`. |
| `sensor.bus`, `sensor.i2c_address` | LabWired peripheral ID of the sensor's I2C bus, for example `i2c1`, and its 7-bit address. |
| `sensor.quantity`, `sensor.unit` | `temperature` in `celsius`, the only reading the wire protocol carries. |
| `sensor.valid_range.min`, `.max` | Plausible readings in `sensor.unit`; `min` is below `max`, both within ±327.67. |
| `reporting.interval_ms` | Reporting interval in milliseconds, above zero. |
| `field_link.kind` | `uart`. |
| `field_link.peripheral` | LabWired peripheral ID of the UART, for example `uart2`. |
| `field_link.baud` | Line rate in baud, above zero. |
| `field_link.tx_pin`, `field_link.rx_pin` | Node-side pins, for example `PA2`. |

[`devices/stm32-bme280/device.yaml`](../devices/stm32-bme280/device.yaml) is a
complete example. `device-check` confirms that the chip manifest, crate, and
features exist, and that the firmware crate supports the chip and wiring.

The firmware build script compiles `node_id` and `reporting.interval_ms` into
the ELF. `NIXY_DEVICE` names the description by absolute path; without it the
build uses the reference device. `cargo xtask firmware-check --device` sets it.

### Live simulated node

`apps/labwired-node` runs a device's firmware in LabWired at real-time speed
and connects its UART to the gateway's field link, in both directions. Try the
whole path with:

```sh
bash bench/check-sim-link.sh devices/stm32-bme280/device.yaml
```

The script runs `cargo xtask device-build <device.yaml> --out <directory>`,
which writes the firmware ELF, the LabWired system manifest, and a copy of the
description into one directory for `labwired-node --build`. The modeled sensor
reads the middle of `sensor.valid_range`. The node warns when it falls more
than 250 ms behind real time, because its readings then arrive late.

### Fault scenarios

`labwired-node --faults <scenario.yaml> --fault-log <path>` faults the readings
between the firmware's UART and the gateway. The log gets one JSON line per
injected fault, with its fault ID. It holds no timestamps: the same scenario
and seed give a byte-identical log. [`bench/faults.yaml`](../bench/faults.yaml)
has one fault of each kind.

| `kind` | Effect | Extra field |
| --- | --- | --- |
| `dropped` | One reading is removed. | |
| `delayed` | One reading, and what follows it, is held back. | `intervals`: 0.75 to 1.5 reporting intervals. |
| `out_of_range` | The value is replaced by one outside `sensor.valid_range`. | |
| `silent` | Several readings in a row are removed. | `count`: at least 3 readings. |

`seed` picks the affected reading from `readings: [first, last]`, counted from
1 since boot. Faults are listed in reading order with an untouched reading
between them, and the first reading is never faulted, so each fault has one
unambiguous symptom.

A fault ID is `<kind>-<node_id>-<boot prefix>-<sequence>`, where the sequence is
that of the affected reading, or of the first missing one. It depends only on
the telemetry, so the injector and the detector name a fault alike without
sharing state ([`crates/node-faults`](../crates/node-faults/src/lib.rs)).

### Supported targets

| Firmware crate | Chip | Sensor wiring | Field link |
| --- | --- | --- | --- |
| `stm32-node` | `stm32f103rb` | BME280 or BMP280 on `i2c1` at `0x77` | `uart2`, 115200 baud, `PA2`/`PA3` |

`device-check` and the firmware build reject anything else and name the field
and the supported values. The LabWired chips below are the likely next ones,
and are rejected today for these reasons:

- `stm32f103c6` and other low-density F103 parts have at most 32 KB of flash.
  `memory.x` and the boot-prefix page assume 128 KB.
- `stm32f401` and other F4 parts have a different flash controller and sector
  layout from the F1 one in `src/flash.rs`.

To add a chip, add its Embassy feature, memory map, and flash driver to a
firmware crate, then an entry in `SUPPORT` in
[`crates/device-description`](../crates/device-description/src/lib.rs).

### Simulation manifests

Generate the LabWired system manifest and smoke-test script for a device, or
run the firmware check from generated manifests:

```sh
cargo xtask device-sim-config devices/stm32-bme280/device.yaml --out target/device-sim/stm32-bme280
cargo xtask firmware-check --device devices/stm32-bme280/device.yaml
```

The second command keeps the manifests it used in the run's `sim-config/`
directory. The chip, node ID, UART, sensor bus, and address come from the
device description. The scenario (temperatures, the 10 ms config change, and
the boot-prefix flash assertions) belongs to `firmware/stm32-node`, so other
firmware crates are rejected. `cargo xtask firmware-check` without `--device`
still uses the committed `bench/stm32-node.*.yaml`, and a unit test keeps the
two equal.

## Run log

A slice run writes `target/slice-runs/<run_id>/run.jsonl`: one JSON object per
line and step, in order. It shows which agent did what, without a human step.

| Field | Meaning |
| --- | --- |
| `run_id` | The run, the same on every line. |
| `step` | Position in the run: 1, 2, 3 and so on. |
| `started_at_ms`, `duration_ms` | Start in Unix milliseconds, and duration. |
| `actor.agent` | Agent profile that ran the step, for example `hermes-dev`. |
| `actor.task` | Task the agent was working on, for example `S1-13`. |
| `command` | The command as typed at the repository root. |
| `result` | `pass` or `fail`. |

Every field is required, unknown fields are rejected, and text must not be
empty. Validate a log with the command below. It names the first bad line and
exits non-zero.

```sh
cargo xtask run-log-check xtask/tests/fixtures/run-log/valid.jsonl
```

## Cards

| Card | Task | Depends on | Done check |
| --- | --- | --- | --- |
| S1-02 | Device description v0 and `cargo xtask device-check` | S1-01 | A valid device passes; three bad fixtures fail with named errors. |
| S1-03 | Generate LabWired manifests from a device description | S1-02 | Generated manifests match the committed bench manifests; `firmware-check` passes from them. |
| S1-04 | Target chip as configuration | S1-02 | An unsupported chip is rejected by name; a second chip is supported, or listed as unsupported with a reason. |
| S1-05 | LabWired firmware UART live into the gateway field link | S1-03 | `bench/check-sim-link.sh`: at least three LabWired records in `/readings`, zero duplicates. |
| S1-06 | Fault scenario and deterministic injector | S1-05 | Tests per fault type; the same seed gives byte-identical logs. |
| S1-07 | Fault detection in `fleet-server`, `GET /faults` | S1-06 | One fault record per injected fault; none on a clean run. |
| S1-08 | Dashboard fault panel | S1-07 | A headless dashboard check finds every fixture fault ID. |
| S1-09 | `bench/check-faults.sh` end to end | S1-08 | Each fault ID appears once in `/faults` and on the dashboard; a clean run reports none. |
| S1-10 | Run log format and validator | S1-01 | The validator passes a good sample and fails one with a missing `actor`. |
| S1-11 | `cargo xtask slice --clean` | S1-04, S1-09, S1-10 | A fresh clone exits 0 with 8 of 8 checks in `result.json` and leaves no process running. |
| S1-12 | Docs close-out | S1-11 | `README.md` and `AGENTS.md` name the entry point; every check above is `pass`. |
| S1-13 | Proof run: a new node with no human step | S1-12 | A new device passes the slice; every run-log step has an agent actor. |

### After S1

A review of LabWired's features on 2026-12-28 added these cards.

| Card | Task | Depends on | Done check |
| --- | --- | --- | --- |
| S1-14 | [MCP server](#connect-a-coding-agent) so coding agents can run the slice and read its run log | S1-11 | `python3 bench/check-mcp.py` gets 8 of 8 checks and every run log step back; a coding agent does the same with only the server's tools. |
| S1-15 | [Slice result and run log](#on-pull-requests) as a comment on every pull request | S1-14 | A pull request shows one comment with the eight checks and the run log, updated by each push; a failing slice shows which check failed. |
| S1-16 | [Swap a part](#swap-a-sensor): the same firmware against a second sensor setup, and a comparison of the two runs | S1-14 | One command runs one firmware file against two sensor setups and reports what differs; a setup the firmware cannot read is reported as such. |
| S1-17 | [Debug the firmware](#debug-the-firmware) without a board, from the command line and the MCP server | S1-14 | `python3 bench/check-debug.py`: an agent reads the value of two readings at the line that sends them, and is told where the firmware was when a line is not reached. |
| S1-18 | [Bus trace, JUnit file](#bus-trace-and-junit-file) and a comparison with `main` on every pull request | S1-15 | The same firmware gives the same trace twice; a changed firmware shows its changed transfers in the pull request comment. |
| S1-19 | [Swap a circuit part](#swap-a-circuit-part): the same firmware with another resistor or capacitor, and a comparison of the voltages | S1-16 | `bash bench/check-swap-part.sh`: a resistor 5 % off passes, a wrong resistor and a wrong capacitor fail. |
