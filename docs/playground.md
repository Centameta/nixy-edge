# LabWired-first development and the 2×3 browser Live Preview

Status: **active plan for the v1 browser showcase** · Last checked: 2026-12-24

**Naming and route:** the v1 showcase is **Live Preview** (or **System Preview**)
at route `/preview` or `/demo`, with the subtitle *"Read-only deterministic
showcase — interactive Playground and backend servers follow in later
phases."* Do not call it a "Playground" (implies interactive code/circuit
editing) or a "Prototype" (implies throwaway work). The file keeps its
historical name `playground.md`; user-facing labels use Live Preview.

**Source of truth:** the Centameta design doc
`Hermes/reference/2026-12-23-centameta-2x3-browser-showcase-design.md` and
decision `t_20261223_2x3_showcase` (`decisions.jsonl` line 14, superseding
`t_75b05d60`, `t_ee4a1157`, and `t_2992d12f` as the default path).

This document defines the active v1 plan for Nixy Edge's browser showcase: a
**pure-browser, strictly deterministic Live Preview** built in **Leptos + Rust
+ WASM**, wired directly to the vendored LabWired WASM engine
(`third_party/labwired/crates/wasm`), opening on a default **2×3 grid** inside
a dynamic seven-pane window model. It replaces the earlier three-panel
read-only slice as the default path (§8); the session schema and fixtures from
that slice stay in the repository for reference.

## 1. Development rule: check LabWired first

Before building any simulation feature — board or chip format, netlist parsing,
ERC, solver, MCU or peripheral model, firmware loading, trace export, CLI,
Python API, MCP surface — check the in-tree LabWired subtree first:

1. Look in `third_party/labwired` (`configs/`, `crates/`, `docs/`,
   `FIDELITY.md`) for an existing feature.
2. If it exists, reuse it: path-depend on the in-tree crate, or call the
   in-tree `labwired` CLI, or build the WASM engine. Do not re-implement it.
3. Only build what LabWired lacks. Record every such gap in §9 of this file
   with the evidence that it is missing. Missing features are deferred until
   evaluated later as either **contribute upstream to LabWired**
   (`w1ne/labwired-core`) or **build in-house**; do not start a parallel
   solver.
4. Do not modify `third_party/labwired` for Nixy Edge work; it is a Git subtree
   with its own lockfile and is updated only through the documented subtree
   merge in `docs/development.md` (and not during a doc or UI task).

## 2. What LabWired already provides (verified)

Checked 2026-12-23 and re-checked 2026-12-24 against the vendored subtree
`third_party/labwired` (imported from `Centameta/labwired` commit `4b5288d`,
2026-12-10, workspace version `0.26.0`) and against upstream
`w1ne/labwired-core` (latest release `v0.27.0`, 2026-12-15; `gh api
repos/w1ne/labwired-core` reports MIT).

| Claim | Verified result | Evidence |
| --- | --- | --- |
| MIT-licensed Rust simulator | MIT, Rust workspace, `Copyright (c) 2026 Andrii Shylenko` | `third_party/labwired/LICENSE`, `Cargo.toml` |
| Runs real compiled firmware on modeled chips | ARM Cortex-M0+/M3/M4/M7/M33, RISC-V, Xtensa LX6/LX7 (ESP32/S3/classic), AVR, PIC24 | `README.md` architecture block; 163 chip configs in `configs/chips/`, 179 system manifests in `configs/systems/` |
| Deterministic | Same ELF and board manifest give the same UART log, GPIO/bus trace, and exit code on the same build and host. No workspace-wide bit-exact cross-host float guarantee is claimed. | `README.md` §"What is LabWired Core?", `docs/RELEASE_DETERMINISM.md` |
| Board is two text files | Chip YAML (`configs/chips/<chip>.yaml`) plus a system manifest YAML (`configs/systems/<system>.yaml`) that names `chip:` and may add `board_io`, `external_devices`, and `cosim_models`. A run also uses an optional `test.yaml` assertion script (`schema_version: "1.2"`). | `configs/chips/stm32f401.yaml`, `configs/systems/adafruit-feather-esp32-v2-bme280.yaml`, `bench/stm32-node.test.yaml`, `third_party/labwired/examples/rc-oscilloscope-lab/system.yaml` |
| Inline analog netlist for the browser | The browser has no filesystem, so analog circuits live inline in `cosim_models[].config.netlist_text` as a SPICE subset; `sources`, `outputs`, and `probes` map GPIO and ADC routes. | `docs/world-analog.md`, `examples/rc-oscilloscope-lab/system.yaml`, `crates/core/src/analog/adapter.rs` |
| CLI | Package `labwired-cli`, binary `labwired`; `labwired test --script ... --firmware ... --analog-trace <csv>` writes `result.json`, `uart.log`, and `waveform.csv`. Already driven by `cargo xtask circuit-check` and `firmware-check`. | `third_party/labwired/crates/cli/Cargo.toml`, `xtask/src/main.rs` |
| Python SDK | `labwired-python` crate (PyO3, `abi3-py39`); published on PyPI as `labwired` `0.27.0`, MIT; `labwired.Sim` runs the simulator in-process. | `third_party/labwired/crates/python/`, `docs/python-sdk.md`, PyPI JSON API |
| MCP server | Not a crate in the Rust workspace. Two surfaces: hosted `https://api.labwired.com/mcp` (OAuth 2.1) and local stdio `npx -y @labwired/mcp` (npm `@labwired/mcp` `0.9.0`, MIT). The repo ships a Claude Code plugin and Agent Skills under `plugins/labwired/`. | `server.json`, `plugins/labwired/.mcp.json`, `docs/agent/mcp.md`, npm registry JSON |
| Browser/WASM engine | `labwired-wasm` crate (`cdylib`, `publish = false`) built with `wasm-bindgen`; a workspace member but not in `default-members`, so a plain workspace build does not build it. Build it explicitly with `wasm-pack build crates/wasm --target web --release`. Exact exports are listed in §2.1. | `third_party/labwired/crates/wasm/Cargo.toml`, `third_party/labwired/Cargo.toml` (`default-members`), `crates/wasm/src/lib.rs` |
| Browser analog models | **Not limited to R, C, L, sources, switches.** The in-core analog engine that compiles to WASM solves resistors, capacitors, inductors, mutual inductance, voltage/current sources, voltage-controlled switches, diodes, BJTs, JFETs, MOSFETs, linear dependent sources, and op-amp/comparator models, with **Newton-Raphson** iteration for nonlinear devices. It refuses subcircuits, model libraries, `.control`, temperature/parameter settings, and AC/DC sweeps, and points at the native-only `ngspice` `external_process` adapter. | `crates/core/src/analog/mod.rs`, `crates/core/src/analog/netlist.rs`, `docs/world-analog.md` |
| Fidelity gaps are published | `FIDELITY.md` (492 lines) lists thin models and shortcuts; the browser surface exposes per-run gaps through `FidelityReport::to_gaps()` (`undecoded_instruction`, `unmapped_mmio`, `unpowered_rail_assumed`). | `FIDELITY.md`, `crates/wasm/src/fidelity_surface.rs` |
| Crates.io availability | **None** of `labwired-core`, `labwired-cli`, `labwired-wasm`, `labwired-python`, `labwired-config`, `labwired-loader` exists on crates.io. Reuse is by in-tree path dependency or the built CLI/WASM asset, never a crates.io version. | crates.io API returned `crate does not exist` (HTTP 404) for all six on 2026-12-24 |
| Version pinned in this repo | Subtree is `0.26.0` (`4b5288d`, 2026-12-10); upstream latest is `v0.27.0` (2026-12-15), which added multi-MCU signals, wireless packet replay, and mixed-signal tests. Do not upgrade the subtree during doc or UI tasks. | `third_party/labwired/Cargo.toml`, `docs/development.md`, `gh api repos/w1ne/labwired-core/releases/latest` |
| `esp` toolchain and `iolinki` gaps | The Espressif `esp` Rust toolchain channel is not installed in the Hermes container (only `1.95.0` and `1.98.1`), and the subtree's `third_party/iolinki` gitlink is uninitialized (empty directory). ESP firmware examples that need `+esp` or IO-Link cannot build here. | `third_party/labwired/examples/esp32c3-hello-world/rust-toolchain.toml` (`channel = "esp"`), `third_party/labwired/third_party/iolinki` (empty), `rustup toolchain list` |

### 2.1 `crates/wasm` export surface (verified from the generated `.d.ts`)

Built with `wasm-pack build crates/wasm --target nodejs --release` and read
from the generated `labwired_wasm.d.ts` (spike, commit `f7ee340e`):

- **6 exported classes and 11 free functions:**
  - `WasmSimulator` (142 methods): constructor `new(firmware)` (legacy,
    hardcoded STM32F107), static `new_from_config(system_yaml, chip_yaml,
    firmware, blobs)` and `new_from_config_with_ngspice_callback(...)`;
    stepping (`step`, `step_batch`, `step_batch_with_work_limit`,
    `step_batch_profile`, `step_single`, `step_with_esp32_aids`); analog and
    trace APIs (`analog_channels`, `analog_series`, `analog_trace_snapshot`,
    `uart_trace_snapshot`); console (`drain_uart_output`,
    `unheard_console_output`, `feed_uart_input`); faults and fidelity
    (`fidelity_gaps`, `supply_status`, `fault_experiment`); snapshots
    (`snapshot_save`, `snapshot_list`, `snapshot_restore`,
    `take_runtime_snapshot`, `apply_runtime_snapshot`); board IO and
    peripherals (`set_board_io_input`, `get_ssd1306_framebuffer`,
    `get_led_state`, `get_peripheral_list`, `set_adc_value`); timing
    (`recommended_tick_interval`, `set_peripheral_tick_interval`,
    `set_idle_fast_forward_enabled`); `free()`.
  - `WasmWorld` (48 methods): static `new_from_resolved(environment_yaml,
    nodes)` and `register_esp32c3_rom(irom, drom)`; the multi-node wrapper
    with analog trace/snapshot and network-report APIs.
  - `WasmFlexRuntime` (32 methods): static `new_from_yaml(yaml)`; the
    YAML-script runtime for flex labs (console, UART/I2C/SPI trace snapshots,
    analog trace).
  - `WasmFlexTestRun` (5 methods): static `run(script_name, script_yaml,
    manifest_yaml, firmware)`; scripted test runs.
  - `AirBus` (13 methods) and `WireBus` (2 methods): multi-node wireless and
    wired buses.
- **Free functions (11):** `analog_ngspice_decks`, `can_recording_summary`,
  `profile_enabled`, `profile_start`, `profile_stop`,
  `set_wifi_ap_public_stats_json`, `wifi_host_fulfill_dns`,
  `wifi_host_fulfill_http`, `wifi_host_net_set_active`,
  `wifi_host_poll_dns_requests`, `wifi_host_poll_http_requests`.

The JS surface is not a documented stable contract: it is generated
wasm-bindgen output pinned to the subtree commit. The Live Preview imports
`WasmSimulator` and calls `new_from_config` directly (§6.1); the spike record
in [`docs/playground-engine-spike.md`](playground-engine-spike.md) holds the
full exercise script and the RC-lab comparison.

### 2.2 Option A built-in fixture (verified in `crates/wasm`)

The design's candidate `esp32c3-hello-world-flash.bin` (240,560 bytes, sha256
`497778a2110a8165350c133b653701af230aecf7f92d55e414a62df583a2e229`) **boots
cleanly in `crates/wasm`** through the browser entry
`WasmSimulator.new_from_config(system_yaml, chip_yaml, firmware, blobs)`:

- **Board and blobs:** `configs/systems/esp32c3-devkit.yaml` plus
  `configs/chips/esp32c3.yaml`. Named blobs required: `esp32c3_irom`
  (`crates/core/roms/esp32c3/esp32c3_rom.bin`, 393,216 bytes), `esp32c3_drom`
  (`esp32c3_drom.bin`, 131,072 bytes), and `esp32c3_flash` (the flash image).
  With `esp32c3_flash` present and no fast-start marker the simulator runs the
  real C3 mask ROM (`new_from_config_riscv_romboot`); the in-repo test for it,
  `wasm_romboot_reaches_app_main` (`crates/wasm/src/lib.rs:3016`), is
  `#[ignore]` because it is long.
- **Measured in the prebuilt nodejs bundle** (`/workspace/nixy-edge/target/wasm-spike/node`, built
  from the same subtree) on 2026-12-24:
  - **Real mask-ROM boot:** reached `ESP-ROM:esp32c3` at 1,000,000 cycles,
    `Calling app_main()` at 46,000,000 cycles, and `Hello world!` at
    47,000,000 cycles; 11.2 s wall time (4.21 M cycles/s).
  - **Fast-start path:** passing the empty marker blob
    `labwired_esp32c3_flash_fast_start` and applying
    `recommended_tick_interval()`, `set_peripheral_tick_interval(...)`, and
    `set_idle_fast_forward_enabled(true)` reached `Calling app_main()` and
    `Hello world!` at 43,000,000 cycles; 4.0 s wall time
    (10.8 M cycles/s).
  - `fidelity_gaps()` returned one `unpowered_rail_assumed` gap (VDD assumed
    ideal 3.3 V because no power net is routed).
- **Selected for Option A Row 1:** `esp32c3-hello-world-flash.bin` with the
  `esp32c3-devkit` manifest and the three named blobs. Use the fast-start
  marker for the interactive first paint; keep the real-ROM path as the
  faithful reference. The output is a real IDF `uart.log` stream for the
  `simulation` pane (`terminal-1` command transcript plus UART log and
  fidelity badge).
- **Analog reference fallback:** `examples/rc-oscilloscope-lab` (STM32F401 +
  R1/C1 inline netlist) still boots cleanly via `new_from_config` with a
  single firmware ELF: 3,360,000 cycles in 2.3 s, 401 analog samples from
  0 to 40 ms, `rc.v_out` last sample `3.277362108230591` V, matching the
  native `cargo xtask circuit-check` `waveform.csv` to 1.11e-7 V. Use it when
  the `circuit`/`simulation` panes need a proven analog waveform; the
  ESP32-C3 fixture above is the primary Option A node.

### 2.3 Local verification quirks

- Run `cargo clean -p fleet-server` if `cargo test --workspace --locked` fails
  `fleet-server` with a stale worktree path before treating it as a code
  failure: a workspace-mode test binary cached from another worktree is reused
  from the shared `target/` cache.
- `third_party/iolinki` is an uninitialized gitlink and the `esp` Rust
  toolchain channel is absent from the Hermes container; do not scope work that
  requires them without a toolchain provisioning step.

## 3. What Nixy Edge already reuses

- `cargo xtask circuit-check` and `firmware-check` build the in-tree LabWired
  CLI and run LabWired test scripts against our firmware and the RC reference
  (`xtask/src/main.rs`).
- The Circuit Lab browser page (`apps/dashboard/src/circuit_lab.rs`, feature
  `circuit-lab`) path-depends on `labwired-config`, `labwired-core`, and
  `labwired-loader`, compiles them to WASM with Trunk, and runs the STM32F401
  RC scenario in the browser without a server (`docs/development.md`). It is
  the proven fallback pattern if the `labwired-wasm` JS surface breaks.
- The STM32 node smoke test uses a LabWired board manifest and test script
  (`bench/stm32-node.system.yaml`, `bench/stm32-node.test.yaml`).

## 4. Prior crates and superseded plans

The 2×3 Live Preview is the default path. The earlier plans and crates are
kept for reference on their existing branches; do not delete them and do not
expand them. Task IDs are the Kanban cards that produced each item.

| Item / task ID | Repo | Status on `main` | Disposition |
| --- | --- | --- | --- |
| `crates/circuit-core` (`t_75b05d60`, `4c4a758d`) | `nixy-edge` | Present, narrowed to Circuit Netlist 1.0 JSON schema, canonical JSON, and ERC (no solver, no WASM facade) | **Superseded as default path / parked** on its existing branch. Do not delete or expand. |
| `crates/sim-core` (`t_ee4a1157`, `5e8a072d`) | `nixy-edge` | Retired and deleted from `main` in `f2674e4e` (#14, task `t_7ae2a239`); `5e8a072d` remains in `main` history | **Superseded as default path / parked** on `task/nixy-edge-sim-core` (`5e8a072d`). Do not recreate or delete. |
| `crates/playground-wasm` (`t_2992d12f`, `12f56ae8`) | `nixy-edge` | Retired and deleted from `main` in `f2674e4e` (#14); the facade commit remains in `main` history | **Superseded as default path / parked** on its existing branch. Do not recreate or delete. |
| Three-panel `session.jsonl` slice (`t_921845c5` `38a5d3a9`, `t_be027f47`, `t_5abd9bf8`, `t_c5a885af`) | `nixy-edge` | Present on `main` (`docs/playground-session.md`, `examples/playground/rc-oscilloscope-lab/session.jsonl`, `cargo xtask validate-session`) | **Superseded as default path** by the 2×3 Live Preview; kept as historical reference (§8). Do not expand. |

Ownership going forward:

- **LabWired owns simulation and board text.** Chip YAML plus system manifest
  YAML, including the inline `cosim_models[].config.netlist_text` SPICE
  subset, is the single source of truth for simulation and is owned by
  LabWired (`third_party/labwired`). The Live Preview uses it directly.
- **`crates/circuit-core` stays only as the Circuit Netlist 1.0 JSON
  projection:** schema, canonical JSON, and ERC, with no solver, no board-text
  parser, and no WASM facade. It is the JSON projection of the board text, not
  a simulation input and not a second source of truth.
- The board-text-to-netlist projection is not built and is lossy for device
  kinds outside the six in blueprint §7.3.3. The Centameta blueprint's §1.3,
  §7.3, and §7.4 still describe the netlist as the primary document and a
  netlist-to-manifest adapter; the chained centameta.com card `t_25a60287`
  supersedes them.

## 5. What must be built beyond LabWired

LabWired provides the board format, the engine, the traces, and the fidelity
report. It does not provide a browser window shell, deterministic command
parsers, or the edge/cloud views. The v1 Live Preview builds only those:

1. **Leptos + Rust + WASM browser shell** hosting the dynamic 7-pane window
   model (§6.2) and wired directly to `third_party/labwired/crates/wasm`
   (`WasmSimulator.new_from_config` built with
   `wasm-pack build crates/wasm --target web --release`, pinned to the subtree
   commit).
2. **Deterministic command/state bus** implementing the single JSON
   event/command envelope (§6.3), replayable from the same command log.
3. **Two deterministic terminals** (`terminal-1`, `terminal-2`) with typed
   command parsers and scripted playback; no LLM calls.
4. **Read-only `circuit` view** rendered from `state_patch`; board text is the
   source of truth and parse errors are shown as text.
5. **Read-only `simulation` view** with waveforms/signals, UART log, and the
   matching `FIDELITY.md` validation-tier badge.
6. **Read-only `edge-device` view** (node → edge gateway → MQTT broker
   topology and message flow) and **read-only `dashboard`** telemetry widgets
   matching the `apps/fleet-server` schema.
7. **Playback controls** (`play`, `pause`, `reset`, `step`, plus input toggles)
   that emit the exact same command strings the terminals accept (§6.5).
8. **Option A deterministic scenario scripts** for both rows (§6.6).

Explicitly not built in v1: MCU or peripheral emulation, SPICE parsing, an
analog solver, ERC, firmware loading, a CLI, a Python SDK, an MCP server,
board manifests, a 3D PCB view, an editor, backend servers, dashboard
containers, WebSockets to live edge devices, API keys, LLM calls, the parked
`code-editor` and `server` panes, or `ngspice` in the browser.

## 6. Live Preview contract (2×3 dynamic windows)

### 6.1 Naming, route, and positioning

The page is **`Live Preview`** (alternatively **`System Preview`**), at route
`/preview` or `/demo`, with the subtitle:

> *"Read-only deterministic showcase — interactive Playground and backend servers follow in later phases."*

- **Browser shell:** Leptos + Rust + WASM wired directly to
  `third_party/labwired/crates/wasm`.
- **Execution location:** Pure browser v1, strictly deterministic (no LLM). Zero backend servers, zero dashboard containers, zero API keys, zero LLM calls.
- **Window model:** all panes are movable, addable, and removable windows
  built in Leptos and subscribed to one shared state/command stream.

### 6.2 Default 2×3 grid and pane types

The first show opens on a **2×3 grid**; opening cells are replaced or added
through the window manager, and the parked pane types stay in the contract but
hidden by default.

```text
Row 1 (Node Device):  terminal-1 | circuit     | simulation
Row 2 (Edge & Cloud): terminal-2 | edge-device | dashboard
```

| Position | Pane ID | Plane | Role in first show | Reuse from LabWired | Thin Leptos layer |
| --- | --- | --- | --- | --- | --- |
| **Row 1, Col 1** | `terminal-1` | `node` | Node Agent Terminal: typed commands, tools, and deterministic script steps to inspect/configure the node circuit, load firmware, and run simulation. | `labwired run` / `labwired test` output shapes (`result.json`, `uart.log`), YAML manifests, MCP tool shapes | Deterministic command parser and scripted playback console (no LLM) |
| **Row 1, Col 2** | `circuit` | `node` | Circuit View: the node circuit that results from `terminal-1` commands. | `configs/chips/` and `configs/systems/` manifests, ERC check model, Wokwi `diagram.json` / KiCad netlist concepts | Read-only SVG/Canvas diagram driven strictly by `state_patch` |
| **Row 1, Col 3** | `simulation` | `node` | Simulation View: waveforms, signals, UART log, and the `FIDELITY.md` validation-tier badge while `terminal-1` runs. | `third_party/labwired/crates/wasm` runtime and analog engine (or deterministic trace replay of LabWired output) | Read-only waveform/signal + UART log view with fidelity badge |
| **Row 2, Col 1** | `terminal-2` | `edge` | Edge & Server Config Terminal: deterministic Nix/MQTT edge configuration scripts and simulated server setup commands. | Outside LabWired scope | Deterministic command parser and scripted playback console (no LLM) |
| **Row 2, Col 2** | `edge-device` | `edge` | Edge Device Setup & Data Flow: node → edge gateway → MQTT broker topology and live data flow. | Outside LabWired scope (consumes simulated node serial/bus output) | Read-only topology and message-flow diagram driven by `state_patch` |
| **Row 2, Col 3** | `dashboard` | `cloud` | Cloud Dashboard: simulated telemetry metrics produced by the Row 2 edge configuration. | Outside LabWired scope | Read-only telemetry widgets matching the `apps/fleet-server` schema |

Parked pane types (defined in the contract, hidden by default in v1):

| Pane ID | Plane | Phase | Purpose |
| --- | --- | --- | --- |
| `code-editor` | `node` | Phase 2+ | Firmware and config source viewer/editor (e.g. `firmware/stm32-node`, Nix modules). |
| `server` | `cloud` | Phase 3 | Live backend orchestration view when company-hosted servers and dashboard containers are packaged as a product. |

### 6.3 Unified state and command contract

Every pane — and every UI control button such as play, pause, reset, or step —
communicates through one deterministic JSON event envelope. Do not create
separate ad-hoc message formats per pane. The envelope, verbatim:

```json
{
  "ts_ms": 0,
  "plane": "node | edge | cloud",
  "pane_id": "terminal-1 | terminal-2 | circuit | simulation | edge-device | dashboard | code-editor | server",
  "command": "optional typed command string issued by terminal or UI control",
  "state_patch": {}
}
```

Contract rules:

1. **Single source of truth:** `terminal-1` commands and the `circuit` and
   `simulation` views render strictly from the same `plane: "node"` event
   stream. `terminal-2` commands and the `edge-device` and `dashboard` views
   render strictly from the same `plane: "edge" | "cloud"` event stream.
2. **UI controls emit commands:** basic human controls in v1 (`play`, `pause`,
   `reset`, `step`, and input toggles) MUST emit the exact same `command`
   strings that the terminals accept — no hidden UI-only state mutations.
3. **Deterministic replay:** given the same initial fixture plus command log,
   every pane MUST produce the exact same state and output.

### 6.4 Two separate deterministic terminals

There are **two separate `Terminal` instances**, not one tall terminal and not
a terminal replaced by `code-editor`:

- **`terminal-1` (`plane: "node"`)** — drives `circuit` and `simulation` in
  Row 1 (node device plane). It loads the built-in LabWired fixture, runs the
  deterministic simulation, and prints structured output (`uart.log`,
  pass/fail status, validation tier).
- **`terminal-2` (`plane: "edge" | "cloud"`)** — drives `edge-device` and
  `dashboard` in Row 2 (edge and cloud plane). It replays the simulated
  Nix/MQTT edge configuration script and server setup with zero live server
  calls.

Both terminals are strictly deterministic (no LLM): typed commands, tools, and
scripted demo sequences share the same command bus. Keep the planes separate:
node events do not render into Row 2 views and edge/cloud events do not render
into Row 1 views.

### 6.5 Playback controls

Basic human playback controls are part of v1 and emit commands, not state:

- **`play`** — start or resume stepping the deterministic script.
- **`pause`** — freeze the script at the current step.
- **`reset`** — return to the fixture's initial state and replay cursor.
- **`step`** — advance exactly one script step or simulation batch.

Each control MUST emit the same `command` string a terminal accepts (for
example `simulation.run.step`, `simulation.pause`, `simulation.reset`) through
the §6.3 envelope. A control is a convenience for typing the command, never a
second mutation path. Given the same fixture and command log, a run driven by
controls and a run driven by typed terminal commands must produce identical
state and output.

### 6.6 Option A demo scenario

**Row 1 — node device plane (`terminal-1` → `circuit` + `simulation`):**

1. `terminal-1` loads the verified built-in fixture
   `esp32c3-hello-world-flash.bin` with `configs/systems/esp32c3-devkit.yaml`
   and `configs/chips/esp32c3.yaml` plus the `esp32c3_irom`, `esp32c3_drom`,
   and `esp32c3_flash` blobs (§2.2).
2. `circuit` updates from the manifest to show the node connections.
3. `terminal-1` runs the deterministic simulation and prints structured output
   (`uart.log`, pass/fail status, validation tier).
4. `simulation` renders the signals/UART output and the matching `FIDELITY.md`
   badge (`Modeled`, `Smoke-tested`, or `Hardware-compared`).
5. Where the show needs analog waveforms, use the proven
   `examples/rc-oscilloscope-lab` baseline (401 samples over 0–40 ms, ≤ 1 µV
   against `cargo xtask circuit-check`).

**Row 2 — edge and cloud plane (`terminal-2` → `edge-device` + `dashboard`):**

1. `terminal-2` replays a deterministic Nix/MQTT edge configuration script
   (simulated, zero live server calls).
2. `edge-device` shows the configured gateway pipeline (`node` → `edge gateway`
   → `MQTT broker`).
3. `dashboard` receives simulated MQTT telemetry frames and renders read-only
   metric widgets matching the `apps/fleet-server` schema.

The scenario is **Option A**: a built-in LabWired node/fixture in Row 1 plus a
simulated Nix/MQTT edge configuration script feeding `dashboard` in Row 2. No
custom board or circuit modelling is required for v1.

## 7. Build acceptance for the v1 Live Preview

- One static page (Leptos + Rust + WASM) with the six visible panes opening on
  the 2×3 grid, no network requests after the initial asset load, no backend,
  no API keys, and no LLM calls.
- `code-editor` and `server` are defined in the contract, parked and hidden by
  default; panes can be moved, added, and removed through the window manager.
- All pane traffic uses the §6.3 envelope; `terminal-1`/Row 1 and
  `terminal-2`/Row 2 stay on their own `plane` streams.
- `play`, `pause`, `reset`, and `step` emit the exact command strings the
  terminals accept, and a control-driven run replays to the same state as a
  typed-command run.
- Replacing the fixture plus command log with another recorded scenario
  changes all panes without code changes.
- The `circuit` view shows components added in a later `state_patch`; the
  `simulation` view shows the trace/UART/fidelity records for the latest run.
- Where analog waveforms are shown, the recorded trace matches native
  `cargo xtask circuit-check` `waveform.csv` at matching timestamps (401
  samples at 100 µs, ≤ 1 µV per sample).
- Option A uses the verified fixture path in §2.2; its boot budget is part of
  the show contract (fast-start ~43M cycles / ~4 s in the node wasm bundle;
  real mask-ROM ~47M cycles / ~11 s).

## 8. Superseded: the three-panel `session.jsonl` slice (historical)

These sections record the earlier three-panel read-only slice from
`t_921845c5` (`38a5d3a9`). It is **superseded as the default path** by §6 but
kept for reference; do not expand it. The schema is frozen in
[`docs/playground-session.md`](playground-session.md), the reference fixture
lives at
[`examples/playground/rc-oscilloscope-lab/session.jsonl`](../examples/playground/rc-oscilloscope-lab/session.jsonl),
and `cargo xtask validate-session` still validates it.

### 8.1 One page, three read-only panels

```text
┌──────────────────────┬────────────────────────┬──────────────────────────┐
│ terminal             │ circuit                │ simulation               │
│ (agent transcript)   │ (live board view)      │ (signals over time)      │
│                      │                        │ opens on first run       │
└──────────────────────┴────────────────────────┴──────────────────────────┘
```

- **Left — terminal.** The transcript of the agent's terminal session.
- **Middle — circuit.** A live view of the board: MCU from the chip file,
  board devices and pins from the system manifest, and components/nets from
  the inline netlist text.
- **Right — simulation.** Hidden until the first run record, then shows the
  trace channels over simulated time and any fidelity gaps.

No panel accepts input. The page has no buttons, no editable fields, and no
keyboard or pointer handler that changes state.

### 8.2 The shared text state

`schema_version` is `"1.0"`. One JSON object per line, monotonically ordered by
`seq`. The full schema is frozen in
[`docs/playground-session.md`](playground-session.md), with a validator at
`cargo xtask validate-session`.

| Record `kind` | Fields | Meaning |
| --- | --- | --- |
| `terminal` | `seq`, `text` | One line (or block) of the agent's terminal transcript: the command and its output. |
| `file` | `seq`, `path`, `content` | Full text of a board file the agent wrote, e.g. `board/chip.yaml` or `board/system.yaml`. |
| `run` | `seq`, `run_id`, `system`, `firmware`, `status`, `stop_reason` | The agent started a simulation run from the terminal. The first `run` record opens the simulation panel. |
| `trace` | `seq`, `run_id`, `format`, `columns`, `data` | Optional recorded trace for a run (CSV text, e.g. LabWired `--analog-trace` `waveform.csv`). |
| `fidelity` | `seq`, `run_id`, `gaps` | Optional LabWired fidelity gaps for the run (`FidelityReport::to_gaps()` or `result.json`). |

Derivation rules: the terminal panel is the `terminal` records in `seq` order;
the circuit panel is the latest `file` record for each board path parsed as
LabWired chip YAML and system manifest YAML; the simulation panel is the first
`run` record plus its `trace`/`fidelity` records for the latest `run_id`. All
three panels are pure functions of `session.jsonl`.

### 8.3 How the agent works and how the page stays server-free

The agent works in its real terminal: it writes the two LabWired board files
and runs the in-tree LabWired CLI (or the LabWired WASM engine). The recorder
appends the terminal lines, file contents, run record, and trace to
`session.jsonl`; the page loads that file as a static asset and replays it.

Two execution paths shared the same text state: recorded replay (the trace
comes from the agent's native `labwired test --analog-trace` run) and the
in-browser run (the page steps the LabWired engine compiled to WASM). The
spike in [playground-engine-spike.md](playground-engine-spike.md) settled the
in-browser path on `labwired-wasm`'s `WasmSimulator` built with
`wasm-pack --target web --release` and pinned to the subtree commit
(`new_from_config`, `step_batch`, `analog_trace_snapshot`, `fidelity_gaps`),
with the Circuit Lab pattern as fallback. That engine decision carries forward
into §2.1 and §6.1.

## 9. Gaps and risks found

- **Not on crates.io.** Every LabWired crate must be used from the in-tree
  subtree; a version bump is a subtree merge, not a Cargo version change.
- **Subtree is one minor behind upstream** (`0.26.0` at `4b5288d` vs `v0.27.0`,
  which adds multi-MCU signals, wireless packet replay, and mixed-signal
  tests). Update deliberately and rerun `cargo xtask circuit-check` and
  `firmware-check`.
- **Browser engine packaging.** `labwired-wasm` is a `cdylib` with
  `publish = false`, not in `default-members`, and has no documented stable JS
  ABI; the hosted UI source is not in the repository. The spike
  ([playground-engine-spike.md](playground-engine-spike.md)) built it with
  `wasm-pack --target web --release` (20.0 MiB wasm) and recommends it, pinned
  to the subtree commit. `--mode no-install` fails because the subtree lock
  pins wasm-bindgen 0.2.121 while the image ships CLI 0.2.130; dropping
  `--mode no-install` needs network. The Circuit Lab page linking
  `labwired-core`, `labwired-config`, and `labwired-loader` is the fallback.
- **Option A boot budget.** `esp32c3-hello-world-flash.bin` needs the real C3
  mask ROM blobs and is the heaviest built-in path: 43M cycles (~4.0 s) with
  the fast-start marker, 47M cycles (~11.2 s) with real mask-ROM boot in the
  node wasm bundle. Its fidelity report carries `unpowered_rail_assumed`
  (VDD assumed ideal 3.3 V). The RC oscilloscope lab is the 2.3 s / 3.36M-cycle
  analog fallback.
- **Toolchain and submodule gaps.** The Espressif `esp` Rust toolchain channel
  is not installed in the Hermes container, and
  `third_party/labwired/third_party/iolinki` is an uninitialized gitlink.
  ESP firmware examples needing `+esp` or IO-Link cannot build here.
- **Worktree cache quirk.** If `cargo test --workspace --locked` fails
  `fleet-server` with a stale worktree path, run `cargo clean -p fleet-server`
  before investigating; a workspace-mode test binary from another worktree is
  reused from the shared `target/` cache.
- **MCP is not offline by default.** The hosted endpoint needs an account and
  network; the local stdio server is an npm package and needs Node plus the
  installed CLI. It is not needed for the Live Preview.
- **Determinism scope.** Same build and host plus same input gives the same
  trace; there is no cross-host bit-exact float guarantee
  (`docs/RELEASE_DETERMINISM.md`). Live Preview claims must stay inside that
  scope.
- **No filesystem in the browser.** Netlists must stay inline in
  `netlist_text`; `ngspice` co-simulation is native-only.
- **Trace size in the command log.** The RC reference is 401 samples; larger
  runs need a cap, decimation, or a referenced trace file. Decide when a
  scenario exceeds the v1 size.
- **Cross-repo contract.** The Centameta blueprint's §7.3 Circuit Netlist 1.0
  and §7.4 LabWired adapter differ from using LabWired's board text directly;
  align them in the chained centameta.com card (`t_25a60287`).

## 10. How the LabWired facts were checked

Commands run from the repository root on 2026-12-23 and re-run on 2026-12-24:

```sh
gh api repos/w1ne/labwired-core --jq '{full_name,license:.license.spdx_id,default_branch}'
gh api repos/w1ne/labwired-core/releases/latest --jq '{tag:.tag_name, published:.published_at, name:.name}'
ls third_party/labwired/configs/chips | wc -l    # 163
ls third_party/labwired/configs/systems | wc -l  # 179
wc -l third_party/labwired/FIDELITY.md           # 492
for c in labwired-core labwired-cli labwired-wasm labwired-python labwired-config labwired-loader; do
  curl -s -A "nixy-edge-check/1.0" https://crates.io/api/v1/crates/$c   # 404 crate does not exist
done
curl -s -A "nixy-edge-check/1.0" https://pypi.org/pypi/labwired/json       # 0.27.0, MIT
curl -s -A "nixy-edge-check/1.0" https://registry.npmjs.org/@labwired%2Fmcp # latest 0.9.0, MIT
```

WASM export and fixture evidence gathered on 2026-12-24 with Node 26.15.1
against the prebuilt `/workspace/nixy-edge/target/wasm-spike/node/labwired_wasm.js`
(built from `third_party/labwired` `4b5288d` by `t_c5a885af`):

- `labwired_wasm.d.ts`: 6 classes (`WasmSimulator` 142 methods, `WasmWorld`
  48, `WasmFlexRuntime` 32, `WasmFlexTestRun` 5, `AirBus` 13, `WireBus` 2),
  11 free functions, and `WasmSimulator.new_from_config(system_yaml,
  chip_yaml, firmware, blobs)` as the config-driven constructor.
- `esp32c3-hello-world-flash.bin` with `esp32c3-devkit` + `esp32c3` manifests
  and the three named blobs: fast-start reached `Calling app_main()` and
  `Hello world!` at 43,000,000 cycles in 4.0 s (10.8 M cycles/s); real
  mask-ROM boot reached them at 46,000,000 / 47,000,000 cycles in 11.2 s
  (4.21 M cycles/s); one fidelity gap (`unpowered_rail_assumed`).
- `examples/rc-oscilloscope-lab`: 401 analog samples over 0–40 ms in 40
  batches of 84,000 cycles (3,360,000 cycles, 2.3 s), `dropped` 0, last
  `rc.v_out` 3.277362108230591 V, reproducing the native trace to 1.11e-7 V.

File evidence: `third_party/labwired/README.md`,
`third_party/labwired/docs/RELEASE_DETERMINISM.md`,
`third_party/labwired/docs/world-analog.md`,
`third_party/labwired/crates/core/src/analog/mod.rs`,
`third_party/labwired/crates/core/src/analog/netlist.rs`,
`third_party/labwired/crates/wasm/Cargo.toml`,
`third_party/labwired/crates/wasm/src/lib.rs`,
`third_party/labwired/crates/wasm/src/world.rs`,
`third_party/labwired/crates/wasm/src/flex.rs`,
`third_party/labwired/crates/wasm/tests/fixtures/`,
`third_party/labwired/crates/core/roms/esp32c3/`,
`third_party/labwired/configs/chips/esp32c3.yaml`,
`third_party/labwired/configs/systems/esp32c3-devkit.yaml`,
`third_party/labwired/crates/cli/Cargo.toml`,
`third_party/labwired/crates/python/Cargo.toml`,
`third_party/labwired/plugins/labwired/README.md`,
`apps/dashboard/src/circuit_lab.rs`, `xtask/src/main.rs`.
