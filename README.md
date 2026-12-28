# nixy-edge

A Rust-first platform for collecting and managing data at sites that cannot
depend on internet access. This clean-slate workspace replaces the unused
automotive prototype. The [Centameta blueprint](https://centameta.com/blogs/2026/12/09_unified_rust_devices.html)
informs the roadmap.

**Current status: local live-data bench.** The node simulator, edge gateway,
and fleet server run locally. The Rust/WASM dashboard displays their live
readings. A separate local simulator page can stop and restart the three
bench processes. A separate STM32 firmware smoke test reads a modeled BME280
in LabWired. Storage is durable: the gateway spools telemetry in embedded
Turso and the fleet server commits readings to SQLite, with replay after an
outage. Hardware deployment is still planned.

## Rust-first fleet architecture

nixy-edge implements the edge tier of Centameta's [Unified Rust-First Fleet & AI Architectural Blueprint](https://centameta.com/blogs/2026/12/09_unified_rust_devices.html). Collection and the safety-critical runtime stay in Rust and NixOS, with the local bench and a shared versioned wire codec proving the data path end to end.

The current stack is Rust + NixOS + Zenoh: the node simulator publishes telemetry, the edge gateway relays it over Zenoh, the fleet server exposes the HTTP readings API, and the Rust/WASM dashboard renders the live readings. MQTT/J1939 vehicle buses, signed OTA, and the blueprint's cloud and AI layers remain roadmap work; [Architecture and roadmap](docs/architecture.md#blueprint-alignment) maps each blueprint layer to its milestone.

## Monorepo layout

```text
apps/
  bench-controller/          Local simulator page and process controls
  node-sim/src/main.rs       Simulated node (implemented)
  edge-gateway/src/main.rs   Zenoh relay with Turso spool and replay (implemented)
  labwired-node/src/main.rs  Device firmware in LabWired, connected to the gateway (implemented)
  fleet-server/src/main.rs   HTTP readings API with SQLite store (implemented)
  dashboard/src/main.rs      Rust/WASM live bench dashboard (implemented)
  model-trainer/src/main.rs  Offline training and model export
crates/
  circuit-core/src/lib.rs    Circuit Netlist 1.0 JSON schema, canonical JSON, ERC (implemented)
  wire-protocol/src/lib.rs   Shared versioned no_std codec (implemented)
  device-description/src/lib.rs  Device description parser and supported targets (implemented)
  node-faults/src/lib.rs     Fault IDs, scenarios, and the field-link injector (implemented)
  storage/src/lib.rs         SQLite reading store with versioned migrations (implemented)
  features/src/lib.rs        Shared feature extraction
  inference/src/lib.rs       Model loading and scoring on edge or server
firmware/
  stm32-node/src/main.rs     Embassy firmware: periodic telemetry, UART field-link protocol, boot-prefix identity (LabWired smoke; physical validation pending)
hosts/
  rpi/                       Pi service and image definitions
  ubuntu/                    Server and database deployment
docs/                        Architecture, roadmap, and contributor guides
bench/                       Local Zenoh config and bench checks (check.sh, check-controller.sh, check-replay.sh, check-field-link.sh, check-sim-link.sh, check-dashboard.sh, check-faults.sh, check-capacity.sh, check-batch.sh, check-restart.sh)
third_party/labwired/        LabWired source subtree and separate Cargo workspace
xtask/                       Rust orchestration for cross-workspace checks
```

## Documentation

- [Circuit Lab](docs/development.md#running-circuit-lab-in-a-browser): run the STM32 RC reference in a browser or [headless](docs/development.md#running-the-headless-circuit-lab-reference).
- [LabWired-first 2×3 Live Preview plan](docs/playground.md): reuse LabWired for simulation; the read-only deterministic Leptos/WASM Live Preview (two terminals, 2×3 grid, no backend or LLM).
- [M1 durable replay plan](docs/m1-durable-replay.md): Turso gateway spool, idempotent SQLite fleet ingestion with ack after commit, and the outage/replay bench check.
- [M2 hardware and offline recovery plan](docs/m2-hardware-recovery.md): UART field link, periodic STM32 node, node-retention decision, spool caps and batching, and the physical-hardware split.
- [S1 simulated slice plan](docs/sim-slice.md): the end-to-end simulated chain, its eight pass/fail checks and current status, and the card list.
- [Development guide](docs/development.md): toolchains, checks, and adding a workspace member.
- [Architecture and roadmap](docs/architecture.md): component boundaries, blueprint alignment, and milestone acceptance criteria.
- [Deployment profiles](docs/deployment-profiles.md): field environments, sensor workloads, and safety, security, and qualification evidence.
- [Architecture decision log](docs/decisions.md): why the layout and bench work this way, what we learned, and what to prove next.
