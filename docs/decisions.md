# Architecture decision log

This log records choices that would be easy to lose or reopen without context.
Use the [architecture roadmap](architecture.md#milestones) for acceptance
criteria and the [development guide](development.md) for commands. When a
decision changes, record what replaced it and why; don't turn this into a
session transcript or a second backlog.

A plan or roadmap written before 2027 never overrules newer decisions here or
the merged code; see [decision 16](#16-the-built-stack-replaces-older-roadmaps).

## 1. Organize by what a component does, not by compiler target

Use one root Cargo workspace for Nixy Edge, with separate native, WASM,
and Cortex-M checks.
`apps/` contains programs running on an OS or in a browser. `firmware/`
contains code running directly on the STM32. `crates/` is for shared Rust
libraries, and `hosts/` describes how to deploy and run software. A Pi
gateway is a Linux app even though the Pi is embedded hardware. The Pi and
Ubuntu server can share a compiler target without sharing a deployment
definition. Cargo's generated `target/` directory isn't source or deployment
configuration.

Keep planned entry points visible as source placeholders. Register a Cargo
package when it has working code and a clear purpose, not just to mirror
every box in the blueprint.

Keep LabWired source in `third_party/labwired` as a Git subtree, with its own
Cargo workspace and lockfile. This supersedes building from a sibling
checkout: the full engine source for our bench travels with Nixy Edge
without making upstream packages root workspace members. The browser
Circuit Lab takes optional path dependencies on the configuration, core,
and ELF loader libraries. These are resolved in the root lockfile but not
compiled by the ordinary dashboard or native product builds. The native
LabWired CLI and reference firmware still build with the LabWired lockfile.
Use [Rust xtask commands](development.md#running-the-headless-circuit-lab-reference)
for cross-workspace checks and review subtree updates separately.

## 2. Simulate the node; run the real gateway and server

The local bench simulates telemetry from an STM32. It runs the actual gateway
and fleet server executables, not emulated Pi or Ubuntu images. The first
browser view is a fixed data-flow diagram, not an electrical circuit designer.
This keeps the path portable to a real Pi without replacing the transport.

The reference bench uses native Zenoh for both traffic legs and the fleet
server's HTTP API for the Leptos/WASM dashboard. Keep those boundaries even
if the bench runs on one laptop. Zenoh's native runtime does not support Tokio's
`current_thread` scheduler; the bench binaries use the multithread scheduler
with one worker rather than switching to `current_thread` to save threads.

## 3. Prove persistence and replay before expanding the platform

The live bench proved one simulator can send readings through the gateway
to the API and the dashboard. Its in-memory history is not durable, and the
simulator currently reuses its record sequence after restart. Neither is
proof that replay works.

The next bench slice is durable gateway buffering and idempotent server
ingestion. Use embedded Turso for the gateway spool; the fleet store is
decided in decision 7 and section 11 (SQLite via `rusqlite` behind
`crates/storage`). Preserve source record identity, make the
server acknowledge only after a committed write, and remove buffered records
only after that acknowledgment. Verify an outage by cutting the upstream
path while collection continues, restarting the gateway, then checking that
the expected readings reach the server without duplicate rows. Keep model
training, signed OTA, and other later steps out of that slice. The schemas,
ack contract, and outage check for this slice are fixed in
[M1 durable replay](m1-durable-replay.md).

## 4. Report what the telemetry actually proves

Topology is not health. The dashboard warns after five seconds without a
received reading in the one-second bench, keeps the last values visible, and
clears the warning when telemetry resumes. Freshness comes from the server's
receipt time, so polling an unchanged history never counts as a new reading.
Stale telemetry does not identify which hop failed. Similarly, a desired
configuration is not proof of application; show applied only after the
target acknowledges the revision.

The managed bench does not expose per-device Zenoh tokens in the dashboard.
The controller's shared router could see an STM32 token with the Pi gateway
off, even though no reading could reach the fleet server. For the first
hardware topology the Pi is the STM32's only upstream path; a Pi outage
must not be presented as evidence that the STM32 itself is off.

## 5. Separate simulator controls from fleet commands

The simulator page controls local bench processes and test inputs. It stays
available when the fleet server is off, and process state is separate from
telemetry health. In the managed bench the controller owns the local Zenoh
router, so switching the gateway process off does not disconnect the node and
server from the routing fabric. The dashboard can later request authorized
fleet operations such as config changes and signed OTA, but it does not stop
bench processes or write simulated registers. This keeps test controls out of the fleet API
and lets us test the real command path against simulated devices.

## 6. Keep field links separate from gateway uplinks

The Zenoh-to-Zenoh bench proves the reference data path; it is not a
requirement for third-party sensors. Translate field protocols at their
adapter boundary and keep buffering, replay, and the fleet API independent
of the input radio or bus. For example, a BLE sensor can report through an
Ethernet-connected gateway without either the sensor or the dashboard
knowing which uplink was used.

## 7. Select Rust components by milestone

Reuse maintained open-source components. Write Nixy Edge application logic
in Rust and prefer Rust implementations for new runtime components,
including storage. Configuration, web assets, and development tooling can
use their native formats. Review native libraries and external system
services when a deployment requires them. A selection below is not a
dependency install or a claim that the component is already integrated.

| Status | Selection | Role and boundary |
| --- | --- | --- |
| In use | [Tokio](https://tokio.rs/), [Zenoh](https://github.com/eclipse-zenoh/zenoh), [Axum](https://github.com/tokio-rs/axum), [Leptos](https://github.com/leptos-rs/leptos) | Keep the native async runtime and transport, fleet and bench HTTP services, and browser WASM UI. Keep browser controls and fleet operations separate. |
| In use | [Serde](https://serde.rs/) and [Postcard](https://github.com/jamesmunns/postcard) | Keep the versioned bench codec allocation-free and `no_std`. Field adapters can use different wire formats. |
| Selected for gateway spool (M1) | [Turso Database](https://github.com/tursodatabase/turso) | Use the `turso` crate for the embedded Rust engine, not `libsql` or the standard SQLx SQLite driver. Verify transactions and restart durability on the Pi before relying on the spool. Fleet storage is selected separately (next row); do not assume Turso's experimental PostgreSQL frontend is a drop-in replacement. Nixy Edge owns source identity, spool limits, idempotent writes, and acknowledgment after commit. |
| Selected for fleet storage (M1) | [SQLite](https://sqlite.org/) via [rusqlite](https://github.com/rusqlite/rusqlite) | Use the bundled `rusqlite` driver behind `crates/storage` for the fleet server's durable reading store and versioned SQL migrations. Key rows by the source node and record IDs so retries are idempotent, and acknowledge only after a committed write. Keep the store behind `crates/storage` so a later PostgreSQL backend can replace it if the Ubuntu deployment needs a server database; the loopback bench runs without a database service. |
| Selected for M2 | [Embassy](https://github.com/embassy-rs/embassy), [probe-rs](https://probe.rs/), and [Centameta's LabWired fork](https://github.com/Centameta/labwired) | Use Embassy on the [NUCLEO-F103RB with BME280](../firmware/stm32-node/README.md), probe-rs for physical debugging, and the in-tree LabWired CLI for firmware tests, not a root Cargo dependency. Keep the gateway native in the local bench and use a physical Raspberry Pi for hardware validation. |
| Selected when diagnostics need export | [tracing](https://github.com/tokio-rs/tracing) and [OpenTelemetry Rust](https://opentelemetry.io/docs/languages/rust/) | Instrument native services with tracing; add OpenTelemetry export when an operating environment needs collection across processes or hosts. Keep diagnostics separate from product telemetry. |

Keep the remaining Rust options conditional rather than adding dependencies
in advance:

- **Field adapters:** use [socketcan-rs](https://github.com/socketcan-rs/socketcan-rs)
  over Linux SocketCAN for a CAN deployment, or [BlueR](https://github.com/bluez/bluer)
  over BlueZ for a BLE deployment. Evaluate [ChirpStack](https://github.com/chirpstack/chirpstack)
  as a separate network service when a profile needs LoRaWAN, not raw LoRa.
- **High-rate sensors:** use [GStreamer's Rust bindings](https://github.com/GStreamer/gstreamer-rs)
  when the selected camera pipeline needs them. The multimedia engine and
  plugins are separate dependencies; review their target support and licenses.
- **STM32 OTA (M4):** evaluate [Embassy Boot](https://github.com/embassy-rs/embassy/tree/main/embassy-boot)
  first. Verify signing, flash layout, interrupted updates, and rollback on
  the target before committing. Pi OS OTA is a separate choice.
- **Analytics (M5):** start with a simple baseline. Evaluate
  [Polars](https://github.com/pola-rs/polars) for feature preparation and
  [Burn](https://github.com/tracel-ai/burn) for Rust training when real data
  warrants them. Select inference separately using model compatibility,
  latency, and memory measurements on the Pi.

Before adding or shipping a dependency, confirm the exact release, license
and redistribution obligations, platform support, and maintenance status.
The first integration remains durable replay. Unlike the live bench's
subscriber readiness chain, the gateway must accept field telemetry before
the fleet server subscribes and while the uplink is down. Cut only the uplink,
restart the gateway, and verify one stored row per source record, including
retry after a committed write whose acknowledgment was lost.

## 8. Check LabWired before building simulation features

The in-tree LabWired subtree already models chips, boards, firmware loading,
an analog engine, traces, and a browser WASM build. Check it first; reuse what
it provides and build only what it lacks, recording each gap in
[`docs/playground.md`](playground.md). The `circuit-core`, `sim-core`, and
`playground-wasm` crates overlap LabWired and are frozen, not extended, for the
browser showcase; §9 records their fate, and §10 records the active 2×3 Live
Preview. LabWired board text (chip YAML plus system manifest YAML) is the
source of truth for simulation, the showcase is pure browser with no backend
server, and §10 supersedes the earlier three-panel `session.jsonl` slice and
the Centameta six-pane blueprint as the default path.

## 9. Retire `sim-core` and `playground-wasm`; keep `circuit-core` as the netlist JSON projection

LabWired board text is the browser showcase's source of truth, so the three PR #10
crates resolve as follows (evidence: `third_party/labwired/examples/rc-oscilloscope-lab/system.yaml`
and `crates/circuit-core/tests/fixtures/rc-oscilloscope-lab.json` encode the same
RC lab in two formats; `crates/circuit-core/Cargo.toml` depends only on `serde`
and `serde_json`).

- **`crates/sim-core` is retired and deleted.** Its MNA DC/RC solver,
  backward-Euler transient step, and `PinDriver` boundary duplicate LabWired's
  in-core analog engine, which is a superset (resistors, capacitors, inductors,
  mutual inductance, sources, switches, diodes, BJTs, JFETs, MOSFETs, dependent
  sources, op-amps/comparators with Newton-Raphson) and already reproduces the
  RC reference: the engine spike measured 1.11e-7 V maximum difference over 401
  samples against native `cargo xtask circuit-check` output. Nothing outside
  the retired facade depended on it.
- **`crates/playground-wasm` is retired and deleted.** Its versioned JSON/WASM
  command facade duplicates `labwired-wasm`, which the engine spike selected
  (`WasmSimulator` via `new_from_config`, `step_batch`,
  `analog_trace_snapshot`, `fidelity_gaps`), and no page consumes its
  `playground_command` envelope: the read-only page replays `session.jsonl` and
  the in-browser run path calls `WasmSimulator` directly.
- **`crates/circuit-core` is kept and narrowed.** It owns only the Circuit
  Netlist 1.0 JSON contract: schema, canonical JSON serialization, and ERC,
  with no solver, no board-text parser, and no WASM facade. It is the JSON
  projection of the board text, not a simulation input and not a second source
  of truth. It stays because the centameta.com blueprint (§1.3, §7.3) and its
  `src/playground/contracts.mjs` scaffold name it as the Rust side of a live
  cross-repo contract, and LabWired's board format is YAML (chip plus system
  manifest) with an inline SPICE subset, not a JSON netlist schema.

Ownership going forward: LabWired owns the board text (chip YAML, system
manifest YAML) and the inline analog netlist syntax
(`cosim_models[].config.netlist_text`); `circuit-core` owns the Circuit Netlist
1.0 JSON projection; `docs/playground.md` §4 states the same split. The
blueprint's §7.4 netlist-to-manifest adapter and its claim that the netlist is
the primary document are out of date; a chained centameta.com card
(`t_d25d55cb`) aligns §1.3/§7.3/§7.4 with this decision. The
board-text-to-netlist projection is not built and is lossy for device kinds
outside the six in §7.3.3.

## 10. 2×3 browser Live Preview: LabWired-first, Leptos + Rust + WASM

This section mirrors decision `t_20261223_2x3_showcase` (superseding
`t_75b05d60`, `t_ee4a1157`, and `t_2992d12f` as the default path) in
Centameta's append-only decision log. The design note of Dec 23, 2026 is kept
outside this repository;
[`docs/playground.md`](playground.md) §2, §4, and §6 carry the full plan and
the verified LabWired facts.

- **Naming:** **Live Preview** or **System Preview** at route `/preview` or
  `/demo`, subtitle *"Read-only deterministic showcase — interactive Playground
  and backend servers follow in later phases."* Never "Playground" (implies
  interactive editing) or "Prototype" (implies throwaway work).
- **Engine:** LabWired-first on vendored `third_party/labwired/`
  (version and commit: [`development.md`](development.md#updating-the-labwired-subtree)). Missing features are deferred until evaluated as
  contribute upstream to LabWired or build in-house; do not upgrade the subtree
  in doc or UI tasks.
- **Browser shell:** Leptos + Rust + WASM wired directly to
  `third_party/labwired/crates/wasm` (`WasmSimulator.new_from_config`, pinned
  to the subtree commit).
- **Window model:** dynamic 7-pane windows (`terminal-1`, `terminal-2`,
  `circuit`, `simulation`, `edge-device`, `dashboard`, plus parked
  `code-editor` and `server`), movable, addable, and removable, sharing one
  JSON event/command envelope (`ts_ms`, `plane`, `pane_id`, `command`,
  `state_patch`). The default opening grid is 2×3: Row 1 (node) `terminal-1` |
  `circuit` | `simulation`; Row 2 (edge & cloud) `terminal-2` | `edge-device` |
  `dashboard`.
- **Determinism:** pure browser v1 — zero backend servers, zero dashboard
  containers, zero API keys, zero LLM calls. `terminal-1` drives the node plane
  (`plane: "node"`) and `terminal-2` drives the edge/cloud plane
  (`plane: "edge" | "cloud"`). Playback controls (`play`, `pause`, `reset`,
  `step`) emit the exact same `command` strings the terminals accept.
- **Option A scenario:** built-in `esp32c3-hello-world-flash.bin` fixture
  (verified to boot in `crates/wasm`) in Row 1 plus a simulated Nix/MQTT edge
  configuration script feeding `dashboard` in Row 2.
- **Prior work:** `crates/circuit-core` is superseded as default path and
  parked (do not delete or expand); `crates/sim-core` and
  `crates/playground-wasm` were retired and deleted in `f2674e4e` (#14) and
  stay parked on their prior branches. The three-panel `session.jsonl` slice is
  superseded as default path and kept for reference.

## 11. M1 durable replay: spool schema, ack after commit, SQLite fleet store

This section closes the two open points of decision 3: the fleet store and the
concrete durable-replay contract. The full plan, schemas, state machine, and
outage check live in [M1 durable replay](m1-durable-replay.md).

- **Record identity:** `(node_id, record_id)` from the version-1 `Telemetry`
  frame, 16 bytes each, preserved unchanged from source to fleet row. No wall
  clock or gateway ID participates in identity.
- **Gateway spool:** `turso` 0.8.4 (`default-features = false`) with a `spool`
  table keyed `UNIQUE (node_id, record_id)`, storing the exact received frame
  bytes plus `received_at_ms` and `committed_at_ms`. Row cap default 10,000
  (`--spool-max-rows` / `NIXY_SPOOL_MAX_ROWS`); eviction removes the oldest
  rows by insertion sequence in the same transaction as the insert and is
  logged.
- **State machine:** receive -> commit to spool -> send oldest-first -> decode
  a version-2 `Ack` matching node and record -> delete row. Timeouts and
  failed replies keep the row pending and retry with backoff; every spool row
  is pending after a crash; nothing is deleted before an ack is decoded.
- **Ack contract:** Zenoh query/reply on `bench/gateway/telemetry` (decision 2
  keeps HTTP for the dashboard). The server commits through `crates/storage`
  and replies with the existing version-2 `Message::Ack` only after the commit
  returns; a duplicate insert is still acknowledged; no wire-protocol change.
- **Fleet storage:** SQLite (bundled 3.55.0) via `rusqlite` 0.44 behind the
  `crates/storage` workspace member, with `readings` keyed
  `UNIQUE (node_id, record_id)` and `PRAGMA user_version` migrations. The
  loopback bench runs without a database service; `crates/storage` remains the
  seam for a later PostgreSQL backend if Ubuntu deployment needs one.
- **Verification:** `bench/check-replay.sh` stops the fleet server while the
  node keeps publishing, kills and restarts the gateway with the same spool,
  restores the server, and asserts every spooled record reached `/readings`
  exactly once, including a lost-ack retry (`--drop-first-ack` bench flag) that
  must leave one row. Container probes verified both crates build and survive
  reopen (Turso also across SIGKILL); Pi durability stays M2 hardware work.
- **Out of scope:** model training, signed OTA, physical Pi validation beyond
  the loopback bench, node-side persistence, and changes to
  `third_party/labwired/`.

## 12. M2 hardware and offline recovery: node retention, UART field link, and spool limits

This section closes the M2 question "do nodes retain readings with neither
gateway available?" and fixes the field-link and capacity contracts. The full
plan, hardware split, and card breakdown live in
[M2 hardware and offline recovery](m2-hardware-recovery.md).

- **Node retention: no.** Sensor nodes do not buffer readings when no gateway
  is reachable in M2. The gateway remains the durability boundary (decision 3
  and the component boundaries in `architecture.md`), and roadmap Phase 4 puts
  ring-buffering on the local collector. A field-link outage drops the samples
  generated while the link is down; the gateway spool covers uplink outages
  only. A node-side journal would need flash wear handling, torn-write
  recovery, a retention cap, boot-persistent identity, and a gateway-to-node
  ack/drain protocol, which the first hardware bench does not need. Revisit if
  a deployment profile requires store-and-forward at the node.
- **Record identity across boots:** the firmware persists an 8-byte boot
  prefix in the last 1 KiB flash page (two CRC-protected slots) and resets the
  sequence to 1 each boot; blank flash means prefix 0, so the first-boot
  golden packet is unchanged. A failed write fails closed (no telemetry) so
  IDs never repeat. `(node, record)` stays the idempotency key; a reused ID
  with a new value is a duplicate and the new value is dropped.
- **UART field link:** line-delimited ASCII hex frames `<KIND> <hex>\r\n`
  (`TELEMETRY`, `CONFIG`, `APPLIED`, reserved `ACK`) carry the existing
  Postcard messages; Telemetry/DesiredConfig/AppliedConfig stay version 1 and
  Ack stays version 2, so there is no Postcard version bump. COBS/binary
  framing is deferred until a link needs the bandwidth. The gateway opens the
  field-link path as a raw byte stream; baud and line settings are applied
  with `stty`.
- **Spool limits:** keep the row cap and add a payload byte cap
  (`--spool-max-bytes`, default 16 MiB); oldest-first eviction runs in the
  same commit transaction until both caps hold and is logged per reason.
  Compaction uses Turso's `experimental_vacuum(true)` `VACUUM` at startup when
  the file is wasteful (verified in-container: 110,592 -> 20,480 bytes with
  rows preserved); schema version stays 1.
- **Batching:** optional `--spool-batch-max` 1..=16 (default 1) sends up to 16
  concatenated version-1 Telemetry frames for one node in one Zenoh query and
  deletes rows after one version-2 Ack carrying up to 16 record IDs; no wire
  change, and the server must be upgraded before enabling it.
- **Verification:** container-verifiable slices use LabWired UART
  injection/stimuli/memory assertions and loopback FIFO/bench checks; physical
  Pi, NUCLEO-F103RB/BME280, and RS-485 Modbus RTU validation are
  hardware-gated and recorded separately from simulation results.
- **Out of scope:** M3 mobile gateway, M4 signed OTA, M5 analytics,
  `third_party/labwired/` changes, PostgreSQL/Ubuntu provisioning beyond the
  minimal server deployment, node-side retention, and uplink auth/TLS.

## 13. M3 mobile gateway: PWA client, phone gateway store, and config conflict policy

This section fixes the M3 client stack, sync contract, and configuration
conflict rules. The full plan, container checks, physical-phone split, and
card breakdown live in [M3 mobile gateway](m3-mobile-gateway.md).

- **Client stack:** a native Rust `apps/mobile-gateway` service (workspace
  member; runs in this container and on Android under Termux) plus a
  Leptos/WASM PWA `apps/mobile-ui` served on loopback by that service.
  Tauri, native Android/Kotlin, and Rust mobile targets are rejected because
  this container has no Android SDK/NDK/JDK/emulator or mobile Rust targets,
  and iOS needs Xcode. The PWA is a viewer/control surface; the Rust daemon
  does collection, storage, and upload. Physical phone installation, radio,
  background limits, and battery stay hardware-gated.
- **Local store and sync:** `apps/mobile-gateway` keeps one embedded Turso
  store keyed `UNIQUE (node_id, record_id)`: pending rows (oldest-first
  upload, row/byte caps, eviction, oversize reject) and acked rows retained
  as a bounded local history for the plot. Telemetry upload reuses the
  existing Zenoh query/reply on `bench/gateway/telemetry` (1..=16 v1
  `Telemetry` frames, v2 `Ack` after commit); no `wire-protocol` change.
  The Pi `edge-gateway` spool is unchanged.
- **Dedupe across phone and Pi:** both receivers subscribe to the node
  stream and upload independently; `(node_id, record_id)` is the key at both
  local stores and the fleet `readings` table (`ON CONFLICT DO NOTHING`;
  first value kept, duplicates acknowledged). The phone preserves the
  source's boot-prefix record IDs and never rewrites them.
- **Config control and conflict policy:** desired and applied configs are
  persisted in `crates/storage` migration `0003_configs.sql`; `GET /config`
  stays node-confirmed applied, `GET /config/desired` is new, and
  `POST /config` is monotonic and durable. Phone requests use a new Zenoh
  queryable `bench/gateway/config` with a JSON `schema: 1` envelope carrying
  `base_revision`; the server accepts only when `base_revision` equals the
  current desired revision and `revision` exceeds both desired and applied
  (compare-and-swap plus monotonic rule). A stale phone request gets
  `conflict` and becomes `rejected_stale`; it never overwrites a newer cloud
  revision and is never auto-retried. The UI shows requested, desired, and
  node-confirmed applied separately.
- **Open and deferred:** uplink auth/TLS and dashboard command authorization
  (M2 §9) remain open; M3 keeps the phone HTTP API loopback-only, uses the
  existing unauthenticated Zenoh network for config control, and defers
  non-loopback HTTP, BLE/GPS phone-as-source, native app packaging, M4
  signed OTA, and M5 analytics.

## 14. M4 signed OTA: package format, separate Pi OS and MCU paths, rollback/heartbeats, and mobile-assisted delivery

This section fixes the M4 signing/package format, the separate Pi OS and MCU
update paths, the rollback and heartbeat rules, and mobile-assisted delivery.
The full plan, container checks, physical-hardware split, and card breakdown
live in [M4 signed OTA](m4-signed-ota.md).

- **Package and signature:** a `NIXYOTA1` container carries a JSON manifest
  (`schema: 1`), payload bytes, and a 64-byte Ed25519 signature over a
  domain-separated manifest (`payload_sha256` commits to the payload). Keys
  are selected by `key_id` from a 1..=4 entry trusted-key list; rotation adds
  a new key id, then removes the old one. Signing uses `ed25519-dalek` 2.2.0
  (`default-features = false`, `digest` feature), verified in-container for
  host and `thumbv7m-none-eabi`; minisign/signify/gpg/ring are rejected
  because the tools/crates are absent or do not match Embassy Boot.
- **Separate update paths:** `pi-os` packages carry the Linux gateway/host
  software bundle (the roadmap's signed Core Engine container) and are
  installed by `apps/ota-agent` into versioned release directories under
  `--root` with an atomic `current` symlink switch, a signed health-check
  command, automatic rollback to the previous release, and startup recovery
  from an interrupted `activating` state. `stm32-node` packages carry a raw
  STM32F103RB image whose `image_signature` is Ed25519 over the SHA-512
  digest, matching Embassy Boot 0.7's `ed25519-dalek` `verify_and_mark_updated`
  convention; a `firmware/stm32-bootloader` evaluation/buildable skeleton
  fixes the candidate active/DFU/state/boot-prefix layout, and real install,
  swap, revert, and power loss stay hardware-gated (M4-H2/M4-H3). Full NixOS
  OS image updates are deferred.
- **Version and replay rules:** `ota-agent` treats the active same
  version+hash as `already_installed`, a failed same version+hash as
  `failed_unchanged`, a version below the floor as `downgrade`, and the same
  version with different bytes as `version_conflict`; the device is the final
  authority on the floor.
- **Rollout status and heartbeats:** `crates/storage` migration `0004_ota.sql`
  and `fleet-server` persist packages, devices, rollouts, and heartbeats;
  HTTP `POST /ota/packages`, `POST /ota/rollouts`, `GET /ota/status` and the
  Zenoh `bench/gateway/ota` queryable expose them. Rollouts use an explicit
  ordered device list with the first device as canary (others offered only
  after the canary reports `active`), pause on any `rolled_back`/`failed`
  report or stale heartbeat, and complete only when every device reports
  `active` at the rollout version.
- **Mobile-assisted delivery:** `mobile-gateway` store schema version 2 adds
  `ota_packages` and `ota_deliveries`; the PWA and `/api/ota` endpoints cache
  a signed package and queue delivery to the Pi's `bench/device/ota`
  queryable. The phone marks a delivery terminal only after the Pi's
  `commit` reply (ack-after-commit) and reports `delivery_ack` to the fleet
  server until accepted; the phone never signs or bypasses Pi verification.
- **Open and deferred:** uplink auth/TLS and command authorization (M2 §9)
  remain open; M4 authenticates artifacts, not callers, keeps HTTP APIs
  loopback-only, and defers dashboard rollout triggers, full OS image
  updates, secure boot/readout protection, HSM key custody, MCU delivery over
  UART from the phone, and M5 analytics.

## 15. M5 scale and analytics: fixed-point EWMA baseline, signed model packages, advisory alerts, and growth caps

This section fixes the M5 baseline model, training data, validation/canary
rules, model package trust connection, server inference/advisory path, and
storage growth caps. The full plan, container checks, physical-hardware split,
and card breakdown live in
[M5 scale and analytics](m5-scale-analytics.md).

- **Training data and baseline:** start with a deterministic integer
  fixed-point EWMA control chart over `temperature_centi_c`
  (`algorithm: "ewma_control"`), shared through `crates/features` and
  `crates/inference`. Train on committed synthetic labeled fixtures plus
  recorded telemetry exported from the fleet SQLite store
  (`model-trainer export`); field telemetry and real accuracy are
  hardware-gated (M5-H2). No LLM sits in the raw-data path, and no external
  ML crate is added; Polars/Burn evaluation stays deferred per decision 7
  until real data warrants the build, license, and memory cost.
- **Validation and canary:** `model-trainer eval --gate` requires at least 50
  normal and 20 anomaly rows, recall ≥ 0.80, precision ≥ 0.80, and
  false-positive rate ≤ 0.05, and writes a canonical `model-eval.json`
  (`passed: true`). A signed model package must include the passing report
  matching the model SHA-256; `xtask model-package` refuses to sign a failing
  or mismatched report and `fleet-server` re-validates it at startup.
  Server canary is an explicit `--advisory-canary-node` scope until restart
  without the flag; edge/Pi bundles use M4's ordered-device canary rollout.
- **Model package and trust list:** add `PackageKind::Model` to
  `crates/ota` (`target: "fleet-server"` for M5; `pi-gateway` reserved for
  the hardware-gated edge decision), with manifest schema 1 and payload files
  `model.json` + `model-eval.json` hashed in the signed manifest. Packages
  use the existing Ed25519 signing and 1..=4 entry `--ota-trusted-keys` trust
  list; key rotation stays manual and `ota_packages` in M4's SQLite schema is
  not changed (fleet-server loads `--advisory-model-package` directly).
- **Inference location and advisory path:** server-side inference in
  `fleet-server` is the M5 default because readings and the dashboard/API
  already live there; `crates/inference` stays platform-neutral and Pi edge
  inference is selected only after M5-H1 measures Pi latency, memory, CPU,
  and storage. Advisories are stored in a new `advisories` table (migration
  `0005_advisories.sql`) and served by loopback `GET /advisories`; the
  dashboard renders a read-only `id="advisory-alerts"` panel. `GET /faults`
  and the deterministic fault rules stay unchanged. Confidence bands are
  `high`/`medium`/`low`; low-confidence or novel anomalies route to
  `needs_human_inspection` and render `Needs Human Inspection`. Advisory is
  decision-support only and never commands a device.
- **Growth caps:** `fleet-server` adds `--readings-max-rows` (default
  10,000,000; ≈1.08 GiB at the measured 115.7 bytes/row) and
  `--advisories-max-rows` (default 100,000), evicting oldest rows in the same
  transaction. Existing gateway spool, phone store, and OTA package caps are
  unchanged; time-based retention/archival remains a follow-up. Container
  measurement (SQLite probe: 115.7 bytes/row, ~931 autocommit rows/s on this
  container filesystem) is re-measured by `bench/check-scale.sh`; Pi
  measurements are M5-H1.
- **Hardware gates and open items:** M5-H1 (Pi inference/storage measurement
  and edge-vs-server decision), M5-H2 (real field telemetry capture/labeling
  and accuracy), and M5-H3 (real fleet canary rollout and technician
  feedback) stay blocked `needs_input` pending owner hardware. Uplink
  auth/TLS and command authorization (M2 §9) remain open; model packages
  authenticate artifacts, not callers, and advisory HTTP stays loopback-only.

## 16. The built stack replaces older roadmaps

Decided by the owner on Dec 30, 2026. A company roadmap from June 2026 named a
Go backend, Kafka, TimescaleDB, React and MQTT. Nixy Edge was built on another
stack, and that stack stays:

| Part | Built and kept | Named in the June 2026 roadmap, not used |
| --- | --- | --- |
| Services | Rust (Tokio, Axum) | Go |
| Transport | Zenoh | Kafka, MQTT |
| Storage | SQLite for the fleet store, Turso for the gateway spool | TimescaleDB |
| Dashboard | Leptos (Rust/WASM) | React |

- **Order of precedence:** a plan, roadmap or blueprint written before 2027
  never overrules newer work or decisions. This log and the merged code win,
  even where an older document says that it wins itself, or that the roadmap
  does.
- **What older plans are for:** background on goals, such as local buffering,
  signed updates and advisory alerts. The milestone plans in `docs/` still cite
  "company roadmap Phase 4" for that reason, which gives that roadmap no say
  over the stack. The milestone plans themselves still apply to the work they
  list.
- **Do not plan a move** to a component in the last column because an older
  document asks for it. A real need, such as a server database for a larger
  deployment (decision 7) or an MQTT field adapter (decision 6), is a new
  decision with its own entry here.

## 17. Our LabWired copy follows the original; our changes stay on a branch

Decided by the owner on Dec 31, 2026. `Centameta/labwired` had three commits of
ours on `main` (an agent guide and commit hooks, no engine code), which blocked
syncing with the original, `w1ne/labwired-core`.

- **`main` is a mirror.** It matches the original exactly and changes only
  through GitHub's fork sync. The three commits are on `centameta-notes`.
- **Our engine changes go on `centameta`,** a branch that takes in new LabWired
  releases by merge. It is created with the first change.
- **Nixy Edge builds only from our copy.** If the original disappears or goes
  private, every version in our copy stays available to us under its MIT
  license.
- The steps are in
  [`development.md`](development.md#updating-the-labwired-subtree).
