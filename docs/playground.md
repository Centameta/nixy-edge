# LabWired-first development and the browser prototype

Status: **plan for the first browser prototype** · Last checked: 2026-12-23

This document refines how Nixy Edge builds simulation features and defines the
first browser prototype on the Centameta page: one read-only page with a
terminal panel, a live circuit view, and a simulation panel, all derived from
one text state, with no backend server.

It narrows the [six-pane playground
blueprint](https://github.com/Centameta/centameta.com/blob/main/docs/PLAYGROUND_ARCHITECTURE.md)
to the first slice: the terminal is the only agent interface, the other two
panels are read-only views, and human input, the code editor, edge-device,
server, and dashboard panes are deferred. The cloud backend and edge device
layer stay parked.

## 1. Development rule: check LabWired first

Before building any simulation feature — board or chip format, netlist parsing,
ERC, solver, MCU or peripheral model, firmware loading, trace export, CLI,
Python API, MCP surface — check the in-tree LabWired subtree first:

1. Look in `third_party/labwired` (`configs/`, `crates/`, `docs/`,
   `FIDELITY.md`) for an existing feature.
2. If it exists, reuse it: path-depend on the in-tree crate, or call the
   in-tree `labwired` CLI, or build the WASM engine. Do not re-implement it.
3. Only build what LabWired lacks. Record every such gap in §5 of this file
   with the evidence that it is missing.
4. Do not modify `third_party/labwired` for Nixy Edge work; it is a Git subtree
   with its own lockfile and is updated only through the documented subtree
   merge in `docs/development.md`.

## 2. What LabWired already provides (verified)

Checked 2026-12-23 against the vendored subtree `third_party/labwired`
(imported from `Centameta/labwired` commit `4b5288d`, 2026-12-10, workspace
version `0.26.0`) and against upstream `w1ne/labwired-core` (latest release
`v0.27.0`, 2026-12-15; `gh api repos/w1ne/labwired-core` reports MIT).

| Claim | Verified result | Evidence |
| --- | --- | --- |
| MIT-licensed Rust simulator | MIT, Rust workspace, `Copyright (c) 2026 Andrii Shylenko` | `third_party/labwired/LICENSE`, `Cargo.toml` |
| Runs real compiled firmware on modeled chips | ARM Cortex-M0+/M3/M4/M7/M33, RISC-V, Xtensa LX6/LX7 (ESP32/S3), AVR | `README.md` architecture block; 163 chip configs in `configs/chips/`, 179 system manifests in `configs/systems/` |
| Deterministic | Same ELF and board manifest give the same UART log, GPIO/bus trace, and exit code on the same build and host. No workspace-wide bit-exact cross-host float guarantee is claimed. | `README.md` §"What is LabWired Core?", `docs/RELEASE_DETERMINISM.md` |
| Board is two text files | Chip YAML (`configs/chips/<chip>.yaml`) plus a system manifest YAML (`configs/systems/<system>.yaml`) that names `chip:` and may add `board_io`, `external_devices`, and `cosim_models`. A run also uses an optional `test.yaml` assertion script (`schema_version: "1.2"`). | `configs/chips/stm32f401.yaml`, `configs/systems/adafruit-feather-esp32-v2-bme280.yaml`, `bench/stm32-node.test.yaml`, `third_party/labwired/examples/rc-oscilloscope-lab/system.yaml` |
| Inline analog netlist for the browser | The browser has no filesystem, so analog circuits live inline in `cosim_models[].config.netlist_text` as a SPICE subset; `sources`, `outputs`, and `probes` map GPIO and ADC routes. | `docs/world-analog.md`, `examples/rc-oscilloscope-lab/system.yaml`, `crates/core/src/analog/adapter.rs` |
| CLI | Package `labwired-cli`, binary `labwired`; `labwired test --script ... --firmware ... --analog-trace <csv>` writes `result.json`, `uart.log`, and `waveform.csv`. Already driven by `cargo xtask circuit-check` and `firmware-check`. | `third_party/labwired/crates/cli/Cargo.toml`, `xtask/src/main.rs` |
| Python SDK | `labwired-python` crate (PyO3, `abi3-py39`); published on PyPI as `labwired` `0.27.0`, MIT; `labwired.Sim` runs the simulator in-process. | `third_party/labwired/crates/python/`, `docs/python-sdk.md`, PyPI JSON API |
| MCP server | Not a crate in the Rust workspace. Two surfaces: hosted `https://api.labwired.com/mcp` (OAuth 2.1) and local stdio `npx -y @labwired/mcp` (npm `@labwired/mcp` `0.9.0`, MIT). The repo ships a Claude Code plugin and Agent Skills under `plugins/labwired/`. | `server.json`, `plugins/labwired/.mcp.json`, `docs/agent/mcp.md`, npm registry JSON |
| Browser/WASM engine | `labwired-wasm` crate (`cdylib`, `publish = false`) built with `wasm-bindgen`; exports `WasmSimulator` (`new`, `new_from_config`, `step`, `step_batch`, `attach_uart_wire`, `fidelity_gaps`, analog trace/snapshot APIs), `WasmWorld`, and `WasmFlexRuntime`. The hosted UI at `app.labwired.com` is not in this repository; the engine has no UI code. | `third_party/labwired/crates/wasm/Cargo.toml`, `crates/wasm/src/lib.rs`, `README.md` |
| Browser analog models | **Not limited to R, C, L, sources, switches.** The in-core analog engine that compiles to WASM solves resistors, capacitors, inductors, mutual inductance, voltage/current sources, voltage-controlled switches, diodes, BJTs, JFETs, MOSFETs, linear dependent sources, and op-amp/comparator models, with Newton-Raphson for nonlinear devices. It refuses subcircuits, model libraries, `.control`, temperature/parameter settings, and AC/DC sweeps, and points at the native-only `ngspice` `external_process` adapter. | `crates/core/src/analog/mod.rs`, `crates/core/src/analog/netlist.rs`, `docs/world-analog.md` |
| Fidelity gaps are published | `FIDELITY.md` (492 lines) lists thin models and shortcuts; the browser surface exposes per-run gaps through `FidelityReport::to_gaps()` (`undecoded_instruction`, `unmapped_mmio`). | `FIDELITY.md`, `crates/wasm/src/fidelity_surface.rs` |
| Crates.io availability | None of `labwired-core`, `labwired-cli`, `labwired-wasm`, `labwired-python`, `labwired-config`, `labwired-loader` exists on crates.io. Reuse is by in-tree path dependency or the built CLI/WASM asset, never a crates.io version. | crates.io API (`crate does not exist` for all six) |
| Version pinned in this repo | Subtree is `0.26.0` (`4b5288d`, 2026-12-10); upstream latest is `v0.27.0` (2026-12-15). | `third_party/labwired/Cargo.toml`, `docs/development.md` |

## 3. What Nixy Edge already reuses

- `cargo xtask circuit-check` and `firmware-check` build the in-tree LabWired
  CLI and run LabWired test scripts against our firmware and the RC reference
  (`xtask/src/main.rs`).
- The Circuit Lab browser page (`apps/dashboard/src/circuit_lab.rs`, feature
  `circuit-lab`) path-depends on `labwired-config`, `labwired-core`, and
  `labwired-loader`, compiles them to WASM with Trunk, and runs the STM32F401
  RC scenario in the browser without a server (`docs/development.md`). This is
  the proven pattern for running the LabWired engine in a browser.
- The STM32 node smoke test uses a LabWired board manifest and test script
  (`bench/stm32-node.system.yaml`, `bench/stm32-node.test.yaml`).

## 4. Crate fate: `sim-core` and `playground-wasm` retired, `circuit-core` narrowed

Decided in [`docs/decisions.md`](decisions.md) §9 (task `t_7ae2a239`):

- **`crates/sim-core` and `crates/playground-wasm` are retired and removed**
  from the workspace, CI, and README. The DC/RC solver duplicated LabWired's
  in-core analog engine, and the JSON/WASM facade duplicated LabWired's WASM
  engine; no page or app consumed either crate.
- **`crates/circuit-core` stays, narrowed** to the Circuit Netlist 1.0 JSON
  contract: schema, canonical JSON, and ERC, with no solver, no board-text
  parser, and no WASM facade. It is the JSON projection of the board text, not
  a simulation input and not a second source of truth.
- **The board text owns simulation.** Chip YAML plus system manifest YAML,
  including the inline `cosim_models[].config.netlist_text` SPICE subset, is
  the single source of truth for the prototype and is owned by LabWired
  (`third_party/labwired`). The prototype uses it directly; `circuit-core` is
  kept only because the centameta.com blueprint names it as the Rust side of
  the Circuit Netlist 1.0 contract.
- The centameta.com blueprint's §1.3, §7.3, and §7.4 still describe the
  netlist as the primary document and a netlist-to-manifest adapter; a chained
  centameta.com card (`t_d25d55cb`) aligns them with this decision.

## 5. What must be built beyond LabWired

LabWired provides the board format, the engine, the traces, and the fidelity
report. It does not provide an agent terminal, a shared text-state session, a
read-only circuit diagram, or a read-only waveform panel. The prototype builds
only those:

1. **Session text state (`session.jsonl`)** — a versioned append-only JSON
   Lines file that is the single source of truth for all three panels (§6).
2. **Terminal transcript renderer** — renders the recorded agent terminal
   lines read-only.
3. **Board-text to diagram projection** — parses the latest chip YAML and
   system manifest YAML (including `board_io`, `external_devices`, and the
   inline `netlist_text` SPICE lines) into a simple node/wire view. No solver,
   no ERC engine: syntax errors are shown as text from the YAML/SPICE parse.
4. **Simulation panel** — hidden until the first run record, then plots the
   trace channels against simulated `time_ns` and lists any fidelity gaps.
5. **Static page shell and replay driver** — loads `session.jsonl` as a static
   asset and renders the panels in record order. No buttons, no inputs, no
   network calls after load, no backend.
6. **Session recorder** — the small step that appends the agent's terminal
   lines, board file writes, run records, and trace output to `session.jsonl`
   while the agent works in its real terminal.

Explicitly not built: MCU or peripheral emulation, SPICE parsing, an analog
solver, ERC, firmware loading, a CLI, a Python SDK, an MCP server, board
manifests, a 3D PCB view, an editor, interactive controls, the other four
blueprint panes, cloud storage, the edge device layer, or `ngspice` in the
browser.

## 6. Prototype design

### 6.1 One page, three read-only panels

```text
┌──────────────────────┬────────────────────────┬──────────────────────────┐
│ terminal             │ circuit                │ simulation               │
│ (agent transcript)   │ (live board view)      │ (signals over time)      │
│                      │                        │ opens on first run       │
└──────────────────────┴────────────────────────┴──────────────────────────┘
```

- **Left — terminal.** The transcript of the agent's terminal session. This is
  the only interface where work happens: the agent edits board text files and
  runs LabWired from a terminal. The panel is a read-only mirror.
- **Middle — circuit.** A live view of the board the agent is building: MCU
  from the chip file, board devices and pins from the system manifest, and
  components/nets from the inline netlist text. It re-renders when a board file
  changes.
- **Right — simulation.** Hidden until the first run record, then shows the
  trace channels over simulated time and any fidelity gaps.

No panel accepts input. The page has no buttons, no editable fields, and no
keyboard or pointer handler that changes state. Visual polish is out of scope.

### 6.2 The shared text state

`schema_version` is `"1.0"`. One JSON object per line, monotonically ordered by
`seq`. The full schema is frozen in [`docs/playground-session.md`](playground-session.md)
and a reference fixture is committed at
[`examples/playground/rc-oscilloscope-lab/session.jsonl`](../../examples/playground/rc-oscilloscope-lab/session.jsonl).
A validator is available via `cargo xtask validate-session`.

| Record `kind` | Fields | Meaning |
| --- | --- | --- |
| `terminal` | `seq`, `text` | One line (or block) of the agent's terminal transcript: the command and its output. |
| `file` | `seq`, `path`, `content` | Full text of a board file the agent wrote, e.g. `board/chip.yaml` or `board/system.yaml`. |
| `run` | `seq`, `run_id`, `system`, `firmware`, `status`, `stop_reason` | The agent started a simulation run from the terminal. The first `run` record opens the simulation panel. |
| `trace` | `seq`, `run_id`, `format`, `columns`, `data` | Optional recorded trace for a run (CSV text, e.g. LabWired `--analog-trace` `waveform.csv`). Used for static replay and for sessions that ran the native CLI. |
| `fidelity` | `seq`, `run_id`, `gaps` | Optional LabWired fidelity gaps for the run (`FidelityReport::to_gaps()` or `result.json`). |

Derivation rules:

- **Terminal panel** = the `terminal` records in `seq` order.
- **Circuit panel** = the latest `file` record for each board path, parsed as
  LabWired chip YAML and system manifest YAML. Components and nets come from
  `cosim_models[].config.netlist_text`; MCU identity from the chip file's
  `name`, `arch`, and `core`; devices and pins from `board_io` and
  `external_devices`. Parse errors are rendered as text.
- **Simulation panel** = the first `run` record and its `trace`/`fidelity`
  records for the latest `run_id`. With no `run` record the panel is not shown.
- All three panels are pure functions of `session.jsonl`. Nothing is stored
  outside it except an ephemeral replay cursor.

Example (abridged):

```jsonl
{"schema_version":"1.0","seq":1,"kind":"terminal","text":"$ edit board/system.yaml"}
{"schema_version":"1.0","seq":2,"kind":"file","path":"board/system.yaml","content":"name: rc-oscilloscope-lab\nchip: board/chip.yaml\n..."}
{"schema_version":"1.0","seq":3,"kind":"terminal","text":"$ labwired test --script test.yaml --firmware rc.elf --analog-trace waveform.csv"}
{"schema_version":"1.0","seq":4,"kind":"run","run_id":"rc-1","system":"board/system.yaml","firmware":"rc.elf","status":"ok","stop_reason":"max_steps"}
{"schema_version":"1.0","seq":5,"kind":"trace","run_id":"rc-1","format":"csv","columns":["time_ns","rc.v_out"],"data":"0,0.00\n100000,0.31\n"}
```

### 6.3 How the agent works and how the page stays server-free

The agent works in its real terminal: it writes the two LabWired board files
and runs the in-tree LabWired CLI (or the LabWired WASM engine). The recorder
appends the terminal lines, file contents, run record, and trace to
`session.jsonl`. The browser page loads that file as a static asset and replays
it. Nothing on the page calls an API, and no process has to run for the page to
work.

Two execution paths share the same text state:

- **Recorded replay (first slice).** The trace comes from the agent's native
  `labwired test --analog-trace` run and is stored in `trace` records. The page
  is fully static; hosting is a static file server or CDN with no application
  server.
- **In-browser run (when the page runs the simulation itself).** The page
  builds the session from the same `file`/`run` records and steps the LabWired
  engine compiled to WASM, as Circuit Lab already does (`labwired-core`,
  `labwired-config`, `labwired-loader`). The generated trace feeds the same
  simulation panel. Still no backend.

The spike in [playground-engine-spike.md](playground-engine-spike.md) settled
this: the page uses `labwired-wasm`'s `WasmSimulator` built with
`wasm-pack --target web --release` and pinned to the subtree commit
(`new_from_config`, `step_batch`, `analog_trace_snapshot`, `fidelity_gaps`).
It takes the board YAML and firmware bytes at runtime, which a
`session.jsonl`-driven page needs. Its JS surface is not a stable contract, so
it is re-vendored and smoke-tested on every subtree update; the Circuit Lab
pattern remains the fallback if that surface breaks.

## 7. First prototype slice and verification

Reference session: the existing LabWired STM32F401 RC lab
(`third_party/labwired/examples/rc-oscilloscope-lab`). The agent adds the
system manifest with `R1` and `C1`, runs it, and the page shows the terminal
transcript, the RC circuit, and `rc.v_out` over 0–40 ms.

Acceptance for the build slice:

- The page is one static page with three panels, no buttons or inputs, and no
  network requests after the initial asset load.
- Replacing `session.jsonl` with another recorded session changes all three
  panels without code changes.
- The circuit panel shows components added in a later `file` record; the
  simulation panel appears only after a `run` record.
- The recorded trace matches the native `cargo xtask circuit-check`
  `waveform.csv` at matching timestamps (401 samples at 100 µs, ≤ 1 µV per
  sample, as in `docs/development.md`).

Follow-up cards (not part of this plan task):

1. **Done** — `session.jsonl` schema frozen in
   [`docs/playground-session.md`](playground-session.md), reference fixture at
   `examples/playground/rc-oscilloscope-lab/session.jsonl`, validator
   `cargo xtask validate-session`.
2. Build the read-only page on the Centameta site and load the fixture.
3. Decide the in-browser engine path (`labwired-wasm` vs the Circuit Lab
   `labwired-core` pattern) after a build spike.
4. **Done** — crate fate decided: `sim-core` and `playground-wasm` retired,
   `circuit-core` narrowed to the Circuit Netlist 1.0 JSON projection (§4,
   [`docs/decisions.md`](decisions.md) §9). A chained centameta.com card aligns
   blueprint §1.3/§7.3/§7.4.

## 8. Gaps and risks found

- **Not on crates.io.** Every LabWired crate must be used from the in-tree
  subtree; a version bump is a subtree merge, not a Cargo version change.
- **Subtree is one minor behind upstream** (`0.26.0` vs `v0.27.0`). Update
  deliberately and rerun `cargo xtask circuit-check` and `firmware-check`.
- **Browser engine packaging.** `labwired-wasm` is a `cdylib` with
  `publish = false` and no documented stable JS ABI; the hosted UI source is
  not in the repository. The spike
  ([playground-engine-spike.md](playground-engine-spike.md)) built it with
  `wasm-pack --target web --release` (20.0 MiB wasm) and recommends it, pinned
  to the subtree commit; the Circuit Lab page linking
  `labwired-core`/`labwired-config`/`labwired-loader` is the fallback.
- **MCP is not offline by default.** The hosted endpoint needs an account and
  network; the local stdio server is an npm package and needs Node plus the
  installed CLI. It is not needed for the prototype.
- **Determinism scope.** Same build and host plus same input gives the same
  trace; there is no cross-host bit-exact float guarantee
  (`docs/RELEASE_DETERMINISM.md`). Prototype claims must stay inside that
  scope.
- **No filesystem in the browser.** Netlists must stay inline in
  `netlist_text`; `ngspice` co-simulation is native-only.
- **Trace size in text state.** The RC reference is 401 samples; larger runs
  need a cap, decimation, or a referenced trace file. Decide when a session
  exceeds the prototype size.
- **Cross-repo contract.** The Centameta blueprint's §7.3 Circuit Netlist 1.0
  and §7.4 LabWired adapter differ from using LabWired's board text directly;
  align them in the follow-up that touches `centameta.com`.

## 9. How the LabWired facts were checked

Commands run from the repository root on 2026-12-23:

```sh
gh api repos/w1ne/labwired-core --jq '{full_name,license:.license.spdx_id,default_branch}'
gh api repos/w1ne/labwired-core/releases/latest --jq '.tag_name'
ls third_party/labwired/configs/chips | wc -l   # 163
ls third_party/labwired/configs/systems | wc -l  # 179
wc -l third_party/labwired/FIDELITY.md           # 492
for c in labwired-core labwired-cli labwired-wasm labwired-python labwired-config labwired-loader; do
  curl -s -A "nixy-edge-check/1.0" https://crates.io/api/v1/crates/$c
done                                             # crate does not exist (all six)
curl -s -A "nixy-edge-check/1.0" https://pypi.org/pypi/labwired/json      # 0.27.0, MIT
curl -s -A "nixy-edge-check/1.0" https://registry.npmjs.org/@labwired%2Fmcp # latest 0.9.0, MIT
```

File evidence: `third_party/labwired/README.md`,
`third_party/labwired/docs/RELEASE_DETERMINISM.md`,
`third_party/labwired/docs/world-analog.md`,
`third_party/labwired/crates/core/src/analog/`,
`third_party/labwired/crates/wasm/Cargo.toml`,
`third_party/labwired/crates/cli/Cargo.toml`,
`third_party/labwired/crates/python/Cargo.toml`,
`third_party/labwired/plugins/labwired/README.md`,
`apps/dashboard/src/circuit_lab.rs`, `xtask/src/main.rs`.
