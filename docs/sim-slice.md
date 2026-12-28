# S1: the simulated slice

S1 proves the platform workflow with one thin chain that runs entirely in
simulation:

```text
simulated sensor node -> gateway -> fleet server -> dashboard
```

One agent, using only this repository, rebuilds the chain from scratch with one
command. Every injected fault shows on the dashboard as detected, and the run
log shows no human step. This file is the working plan for S1; the M1 and M2
milestones in [the architecture guide](architecture.md#milestones) keep their
names and scope.

S1 proves logic and workflow. It does not prove radio behaviour, timing
jitter, power draw, sensor accuracy, or that a physical device works.

## Status against the milestone checks

Audited on 2026-12-28 at `8c133da5`. `pass` means a repeatable command in this
repository proves the check, `partial` means only part of it is proven, and
`missing` means nothing implements it.

| # | Check | Status | Evidence and gap |
| --- | --- | --- | --- |
| 1 | A node is defined from a device description and its firmware builds. | partial | `cargo xtask firmware-check` builds `firmware/stm32-node`. There is no device description. |
| 2 | The node runs in simulation and produces readings. | partial | `cargo xtask firmware-check` boots the firmware in LabWired and matches four `TELEMETRY` frames. The run is a bounded test with hand-written manifests in `bench/stm32-node.*.yaml`. |
| 3 | The gateway receives node data over the simulated link. | partial | `bash bench/check-field-link.sh` passes with a shell fixture writing the frames. LabWired UART output does not reach the gateway. |
| 4 | The server receives data from the gateway and stores it. | pass | `bash bench/check.sh --dashboard` and `bash bench/check-field-link.sh` read committed records back from a SQLite `--db`. |
| 5 | The dashboard shows live readings from the stored data. | partial | A manual headless Chromium run showed the latest temperature updating. `bench/check.sh --dashboard` checks only the served page title, so no script in the repository proves rendering. |
| 6 | Each injected fault type appears on the dashboard as a detected fault. | missing | No injector, no detection, no fault panel. |
| 7 | One command rebuilds the whole chain from scratch and the checks above pass again. | missing | No such `xtask` subcommand in `xtask/src/main.rs`. |
| 8 | No human step was needed; the run log shows which agent did each step. | missing | No run log format or writer. |

The fault types are a dropped message, an out-of-range reading, a node that
goes silent, and a delayed message.

At the audited commit, M2-1 to M2-11 are merged and M2-12 (docs close-out) is
open. The hardware cards M2-13 to M2-16 stay held until S1 closes.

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

Check 5 needs a scripted rendering assertion. S1-08's headless dashboard check
is the natural place for it: assert a live reading as well as the fault IDs.
