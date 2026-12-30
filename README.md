# nixy-edge

A Rust-first platform for collecting and managing data at sites that cannot
depend on internet access. This clean-slate workspace replaces the unused
automotive prototype. The [Centameta blueprint](https://centameta.com/blogs/2026/12/09_unified_rust_devices.html)
informs the roadmap.

**Current status: the simulated slice (S1) and the container-verifiable M2,
M3, M4, and M5 slices work end to end.** STM32 firmware built from a device
description runs in LabWired with a modeled BME280. Its readings go through
the edge gateway and fleet server to the Rust/WASM dashboard, which also lists
detected node faults. Storage is durable: the gateway spools telemetry in
embedded Turso and the fleet server commits readings to SQLite, with replay
after an outage. M2 adds the UART field link, spool caps, batching, and
restart identity; M3 adds the phone-side `mobile-gateway` with its own Turso
store, the Leptos/WASM PWA (`apps/mobile-ui`) with a local plot and config
view, offline upload and retry, dedupe across phone and Pi, and a durable
fleet config store with a compare-and-swap conflict policy. M4 adds signed
Ed25519 OTA packages (`crates/ota`), the `apps/ota-agent` install and rollback
agent, fleet-server rollouts and heartbeats with a read-only dashboard status
panel, mobile-assisted delivery from the phone PWA, and the
`firmware/stm32-bootloader` Embassy Boot evaluation for the STM32 MCU path.
M5 adds storage and ingestion measurement with readings and advisory growth
caps (`bench/check-scale.sh`), the schema-1 fixed-point EWMA baseline shared by
`crates/features`, `crates/inference`, and `apps/model-trainer`, signed `model`
packages (`crates/ota`, `cargo xtask model-package`), server-side advisory
scoring with confidence bands and `GET /advisories` in the fleet server, a
read-only dashboard advisory alerts panel, and deterministic
`node-sim --replay` datasets (`bench/check-advisory.sh`).
All of it is simulation or container checks; physical hardware
(M2-13..M2-16), physical phone validation (M3-H1, M3-H2), physical OTA
validation (M4-H1..M4-H3), and the M5 hardware steps (M5-H1..M5-H3: Pi
inference measurement, field telemetry capture, and fleet canary rollout) are
still pending.

## Try it in one container

All you need is Docker and about 25 GB of free disk:

```sh
git clone https://github.com/Centameta/nixy-edge && cd nixy-edge
docker build -t nixy-edge-try .   # once: 15 to 20 minutes on 4 cores
docker run --rm nixy-edge-try     # about a minute, works offline
```

The run takes the STM32 node's firmware through three steps, all in
simulation:

1. It swaps the node's BME280 for a BMP280 and compares the readings at five
   temperatures.
2. It changes a resistor in an RC circuit from 10k to 10.5k and compares the
   voltages that the firmware measures.
3. It runs the S1 slice from a clean rebuild: firmware in LabWired, edge
   gateway, fleet server and dashboard. It injects every fault type and prints
   the eight checks (shortened here):

```text
check 1: Pass - A node is defined from a device description and its firmware builds
check 2: Pass - The node runs in simulation and produces readings
check 3: Pass - The gateway receives node data over the simulated link
check 4: Pass - The server receives data from the gateway and stores it
check 5: Pass - The dashboard shows live readings from the stored data
check 6: Pass - Each injected fault type appears on the dashboard as a detected fault
check 7: Pass - One command rebuilds the whole chain and the checks above pass
check 8: Pass - No human step was needed, and the run log names the agent of each step
```

To keep the results, add `-v "$PWD/try-out:/out" -e NIXY_TRY_OUT=/out`. For a
shell with the same tools, run `docker run --rm -it nixy-edge-try bash`, then
try `cargo xtask debug --break main.rs:224 --print sequence` to stop the
firmware at a source line. [`scripts/try.sh`](scripts/try.sh) is the whole
tour, and it also runs in a checkout with the
[development environment](docs/development.md). The image uses the
repository's pinned Nix environment, so the same flake gives you the same
toolchain outside Docker.

The firmware runs in [LabWired](https://labwired.com), an MIT-licensed
firmware and circuit simulator by Andrii Shylenko
([upstream](https://github.com/w1ne/labwired-core)), vendored in
`third_party/labwired`. These are modeled results, not hardware measurements.
The container is tested on x86-64 Linux; on Apple silicon Docker builds an
arm64 image, which has not been tried yet.

With the development environment instead of Docker, build the whole chain,
inject faults and check the result with one command:

```sh
cargo xtask slice --clean
```

[Run the slice](docs/sim-slice.md#run-the-slice) lists what it needs and
writes. Claude Code and Cursor can also run it
[as MCP tools](docs/sim-slice.md#connect-a-coding-agent). For a bench without
firmware, with a page to stop and restart its processes, see
[Running the local bench](docs/development.md#running-the-local-bench).

## Rust-first fleet architecture

nixy-edge implements the edge tier of Centameta's [Unified Rust-First Fleet & AI Architectural Blueprint](https://centameta.com/blogs/2026/12/09_unified_rust_devices.html). Collection and the safety-critical runtime stay in Rust and NixOS, with the local bench and a shared versioned wire codec proving the data path end to end.

The current stack is Rust + NixOS + Zenoh: the node simulator publishes telemetry, the edge gateway relays it over Zenoh, the fleet server exposes the HTTP readings API, and the Rust/WASM dashboard renders the live readings. The phone-side mobile gateway stores and plots readings locally and syncs through the same fleet server; the M4 container slice adds signed OTA packages, rollouts, and mobile-assisted delivery; and the M5 container slice adds the fixed-point EWMA baseline, signed `model` packages, and server-side advisory alerts with confidence bands (`GET /advisories`). MQTT/J1939 vehicle buses and the blueprint's cloud layers remain roadmap work; Pi edge inference, field accuracy, and fleet canary validation (M5-H1..M5-H3) and physical OTA validation on a Pi and NUCLEO-F103RB are hardware-gated; [Architecture and roadmap](docs/architecture.md#blueprint-alignment) maps each blueprint layer to its milestone.

## Monorepo layout

```text
apps/
  bench-controller/          Local simulator page and process controls
  node-sim/src/main.rs       Simulated node (implemented)
  edge-gateway/src/main.rs   Zenoh relay with Turso spool and replay (implemented)
  labwired-node/src/main.rs  Device firmware in LabWired, connected to the gateway (implemented)
  fleet-server/src/main.rs   HTTP readings, config, OTA, and advisory API with SQLite store (implemented)
  dashboard/src/main.rs      Rust/WASM live bench dashboard with read-only OTA status and advisory alerts (implemented)
  mobile-gateway/src/main.rs Phone-side Turso store, upload, config queue, OTA cache/delivery, HTTP API (implemented)
  mobile-ui/src/main.rs      Leptos/WASM PWA local plot, config view, and OTA Updates (implemented)
  ota-agent/src/main.rs      Signed OTA verify/stage/activate/rollback agent with loopback status API (implemented)
  model-trainer/src/main.rs  Dataset export, EWMA baseline training, and evaluation CLI (implemented)
crates/
  circuit-core/src/lib.rs    Circuit Netlist 1.0 JSON schema, canonical JSON, ERC (implemented)
  wire-protocol/src/lib.rs   Shared versioned no_std codec (implemented)
  device-description/src/lib.rs  Device description parser and supported targets (implemented)
  node-faults/src/lib.rs     Fault IDs, scenarios, and the field-link injector (implemented)
  local-web/src/lib.rs       Keeps web pages from other sites away from the local HTTP APIs (implemented)
  storage/src/lib.rs         SQLite reading, fault, config, OTA, and advisory state store with versioned migrations (implemented)
  ota/src/lib.rs             Signed NIXYOTA1 package format, manifest, Ed25519 verification, MCU image signature, model packages (implemented)
  features/src/lib.rs        Schema-1 fixed-point temperature feature constants and EWMA state, no_std (implemented)
  inference/src/lib.rs       Model artifact and evaluation report validation, scoring, confidence bands, and routing (implemented)
firmware/
  stm32-node/src/main.rs     Embassy firmware: periodic telemetry, UART field-link protocol, boot-prefix identity, signed MCU package path (LabWired smoke; physical validation pending)
  stm32-bootloader/          Embassy Boot evaluation for the STM32F103RB OTA layout, memory.x, host layout tests (compile/link only; hardware-gated)
hosts/
  rpi/                       Pi gateway deployment notes, OTA root/systemd, and M4/M5 hardware-gated evidence sections
  ubuntu/                    Server and database deployment
  mobile/                    Phone build, device check and runbook (M3-H1a, M3-H1b, M3-H2)
docs/                        Architecture, roadmap, and contributor guides
bench/                       Local Zenoh config, fixtures, and bench checks (check.sh, check-controller.sh, check-replay.sh, check-field-link.sh, check-sim-link.sh, check-dashboard.sh, check-faults.sh, check-swap.sh, check-swap-part.sh, check-debug.py, check-mcp.py, check-capacity.sh, check-batch.sh, check-restart.sh, check-mobile-ui.sh, check-mobile-gateway.sh, check-mobile-dedupe.sh, check-mobile-config.sh, check-ota-agent.sh, check-ota-rollout.sh, check-ota-recovery.sh, check-mobile-ota.sh, check-ota-mcu.sh, check-advisory.sh, check-scale.sh)
third_party/labwired/        LabWired source subtree and separate Cargo workspace
xtask/                       Rust orchestration for cross-workspace checks
```

## Documentation

- [Circuit Lab](docs/development.md#running-circuit-lab-in-a-browser): run the STM32 RC reference in a browser or [headless](docs/development.md#running-the-headless-circuit-lab-reference).
- [LabWired-first 2×3 Live Preview plan](docs/playground.md): reuse LabWired for simulation; the read-only deterministic Leptos/WASM Live Preview (two terminals, 2×3 grid, no backend or LLM).
- [M1 durable replay plan](docs/m1-durable-replay.md): Turso gateway spool, idempotent SQLite fleet ingestion with ack after commit, and the outage/replay bench check.
- [M2 hardware and offline recovery plan](docs/m2-hardware-recovery.md): UART field link, periodic STM32 node, node-retention decision, spool caps and batching, and the physical-hardware split.
- [M3 mobile gateway plan](docs/m3-mobile-gateway.md): Leptos/WASM PWA client, phone local store and plot, Zenoh sync/dedupe, and the durable config conflict policy (container slices M3-1..M3-13, physical-phone split M3-H1..M3-H2).
- [M4 signed OTA plan](docs/m4-signed-ota.md): signed Ed25519 packages, Pi OS/host bundle activation with health-checked rollback, fleet rollout/heartbeat status, mobile-assisted delivery, and the STM32 Embassy Boot evaluation (container slices M4-1..M4-14, physical-hardware split M4-H1..M4-H3).
- [M5 scale and analytics plan](docs/m5-scale-analytics.md): storage/ingestion measurement and caps, a fixed-point EWMA baseline, historical-label validation, signed model packages, server-side advisory alerts with confidence bands and Needs Human Inspection routing, and the hardware-gated Pi/field/canary steps (container slices M5-1..M5-11, hardware split M5-H1..M5-H3).
- [S1 simulated slice](docs/sim-slice.md): the end-to-end simulated chain, how to run it and add a device, and its eight pass/fail checks.
- [Development guide](docs/development.md): toolchains, checks, and adding a workspace member.
- [Architecture and roadmap](docs/architecture.md): component boundaries, blueprint alignment, and milestone acceptance criteria.
- [Deployment profiles](docs/deployment-profiles.md): field environments, sensor workloads, and safety, security, and qualification evidence.
- [Architecture decision log](docs/decisions.md): why the layout and bench work this way, what we learned, and what to prove next.

## License

nixy-edge is licensed under the [Apache License 2.0](LICENSE). LabWired in
`third_party/labwired`, and the LabWired files copied into
`examples/playground`, keep their own MIT license and copyright notices.
