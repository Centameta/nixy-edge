# Changelog

All notable changes to nixy-edge are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed

- ERC checks in `crates/circuit-core` and edge-gateway argument parsing are split into helpers with no behavior change; complexity sites drop from 5 to 2 ([#142](https://github.com/Centameta/nixy-edge/pull/142)).
- Unit tests cover the `cargo xtask slice` runner, milestone checks, JUnit output and run-id helpers; line coverage baseline moves from 83.2% to 90.6% (measured 90.0% -> 90.6%) and `xtask/src/slice.rs` from 48.3% to 92.8% ([#141](https://github.com/Centameta/nixy-edge/pull/141)).

### Fixed

- `fleet-server` recovers from a poisoned storage or freshness lock and reports an invalid default bind address as a configuration error instead of panicking; panic sites in non-test code drop from 28 to 17 ([#139](https://github.com/Centameta/nixy-edge/pull/139)).
- `fleet-server` reports a failed blocking storage task and an unencodable acknowledgment as errors instead of panicking; panic sites in non-test code drop from 17 to 7 ([#140](https://github.com/Centameta/nixy-edge/pull/140)).

## [0.3.0] - 2027-01-01

### Fixed

- A rejected update offer no longer raises the lowest version a device accepts, so one bad message cannot block later updates ([#117](https://github.com/Centameta/nixy-edge/pull/117)).
- Rollouts survive an agent restart, a download longer than the heartbeat timeout and an old failure that is reported again ([#118](https://github.com/Centameta/nixy-edge/pull/118)).
- A phone delivery is retried when the device is busy, and one unreachable device no longer blocks the others ([#121](https://github.com/Centameta/nixy-edge/pull/121)).
- A node gets its settings back after a restart, and a node that never reports is flagged ([#122](https://github.com/Centameta/nixy-edge/pull/122)).
- The node firmware receives settings by interrupt and keeps its boot prefix through a power cut; tested in the simulator only ([#120](https://github.com/Centameta/nixy-edge/pull/120)).
- The local web servers refuse requests from other sites, and the phone app shows the gateway's current page ([#124](https://github.com/Centameta/nixy-edge/pull/124)).
- A reading counts as delayed after 1.95 reporting intervals instead of 1.5, so firmware timing overhead and a busy CI machine no longer raise a false delayed fault ([#108](https://github.com/Centameta/nixy-edge/pull/108)).
- The gateway stamps a field-link reading when it reads the frame, not after the previous one is delivered, so a busy uplink no longer makes on-time readings look delayed ([#98](https://github.com/Centameta/nixy-edge/pull/98)).
- `cargo xtask slice` and the firmware debugger use the configured build folder when `CARGO_TARGET_DIR` is set, and the slice run log keeps a relative program path instead of a machine's full path ([#125](https://github.com/Centameta/nixy-edge/pull/125), [#128](https://github.com/Centameta/nixy-edge/pull/128)).

### Changed

- LabWired is now `0.28.0` (`Centameta/labwired` commit `99de6d33f70d955c938ddfaa5326261c7945d159`), up from `0.26.0`. `docs/development.md` says how to update it and where our own engine changes go ([#136](https://github.com/Centameta/nixy-edge/pull/136)).
- The workspace `license` field now says `Apache-2.0`, matching `LICENSE`; it said `MIT` before ([#116](https://github.com/Centameta/nixy-edge/pull/116)).
- Development builds keep line numbers but no other debugging data, and packages from outside the workspace build without incremental files, so `target/` is less than half the size. For a debugger, build with `--profile debugging` ([#135](https://github.com/Centameta/nixy-edge/pull/135)).
- Older roadmaps no longer overrule the built stack (Rust, Zenoh, SQLite, Leptos); see decision 16 in `docs/decisions.md` ([#133](https://github.com/Centameta/nixy-edge/pull/133)).

### Added

- Local pre-commit hooks (`.pre-commit-config.yaml`): `cargo fmt --all --check` and the CI clippy command (`cargo clippy --workspace --locked --all-targets -- -D warnings`) run on commit and push. Install with `pre-commit install --hook-type pre-commit --hook-type pre-push` ([#132](https://github.com/Centameta/nixy-edge/pull/132)).
- A paused rollout can be resumed or cancelled ([#123](https://github.com/Centameta/nixy-edge/pull/123)), and the update agent can restart the gateway after an update ([#126](https://github.com/Centameta/nixy-edge/pull/126)).
- M5, scale and analytics: a readings cap and an advisory store with migration `0005`, `crates/features`, `crates/inference`, the `model-trainer` export, train and eval commands, signed model packages (`cargo xtask model-package`), fleet-server scoring with `GET /advisories`, the dashboard advisory alerts panel, `node-sim --replay`, and the `check-advisory.sh` and `check-scale.sh` bench checks ([#109](https://github.com/Centameta/nixy-edge/pull/109) to [#115](https://github.com/Centameta/nixy-edge/pull/115), [#119](https://github.com/Centameta/nixy-edge/pull/119), [#127](https://github.com/Centameta/nixy-edge/pull/127), [#129](https://github.com/Centameta/nixy-edge/pull/129) to [#131](https://github.com/Centameta/nixy-edge/pull/131)). Checked in containers and the simulator only; Pi inference measurement, field telemetry capture and a real fleet canary rollout remain hardware-gated.
- M4, signed updates: `crates/ota`, `apps/ota-agent`, canary rollouts, delivery through the phone and the `stm32-bootloader` evaluation ([#77](https://github.com/Centameta/nixy-edge/pull/77) to [#81](https://github.com/Centameta/nixy-edge/pull/81), [#90](https://github.com/Centameta/nixy-edge/pull/90), [#91](https://github.com/Centameta/nixy-edge/pull/91), [#94](https://github.com/Centameta/nixy-edge/pull/94), [#99](https://github.com/Centameta/nixy-edge/pull/99) to [#102](https://github.com/Centameta/nixy-edge/pull/102), [#104](https://github.com/Centameta/nixy-edge/pull/104) to [#107](https://github.com/Centameta/nixy-edge/pull/107)). Checked in containers and the simulator only.
- M3, phone gateway: `apps/mobile-gateway` and `apps/mobile-ui` with offline readings, upload, deduplication and settings ([#57](https://github.com/Centameta/nixy-edge/pull/57) to [#59](https://github.com/Centameta/nixy-edge/pull/59), [#61](https://github.com/Centameta/nixy-edge/pull/61) to [#62](https://github.com/Centameta/nixy-edge/pull/62), [#67](https://github.com/Centameta/nixy-edge/pull/67) to [#76](https://github.com/Centameta/nixy-edge/pull/76), [#82](https://github.com/Centameta/nixy-edge/pull/82), [#84](https://github.com/Centameta/nixy-edge/pull/84) to [#87](https://github.com/Centameta/nixy-edge/pull/87)). Checked on an Android emulator, not on a phone.
- M2, hardware and offline recovery: UART field-link framing and the gateway's field-link adapter, periodic telemetry and settings over UART in the `stm32-node` firmware with a boot-prefix flash identity, a spool byte cap with eviction and compaction, batching up to 16 records per acknowledgment, and the `check-field-link.sh`, `check-capacity.sh`, `check-batch.sh` and `check-restart.sh` bench checks ([#27](https://github.com/Centameta/nixy-edge/pull/27) to [#38](https://github.com/Centameta/nixy-edge/pull/38)). Checked in the simulator and containers only; the Pi and sensor-board checks remain hardware-gated.
- M1, durable storage: an SQLite reading store with versioned migrations, the fleet server acknowledges a reading only after committing it, the gateway spools telemetry in Turso and deletes a record only after the version 2 ack, and `bench/check-replay.sh` covers an outage, a gateway restart and a lost-ack retry ([#20](https://github.com/Centameta/nixy-edge/pull/20) to [#24](https://github.com/Centameta/nixy-edge/pull/24)). Checked in containers only.
- Simulated slice S1: `cargo xtask slice --clean` runs the node firmware through to the dashboard, injects faults and checks that they are detected; with device descriptions, a sensor swap, a circuit part swap, an MCP server and firmware debugging ([#40](https://github.com/Centameta/nixy-edge/pull/40) to [#56](https://github.com/Centameta/nixy-edge/pull/56), [#63](https://github.com/Centameta/nixy-edge/pull/63) to [#66](https://github.com/Centameta/nixy-edge/pull/66), [#88](https://github.com/Centameta/nixy-edge/pull/88), [#89](https://github.com/Centameta/nixy-edge/pull/89), [#93](https://github.com/Centameta/nixy-edge/pull/93)).
- Quality checks with a scorecard, and an evidence pack for `wire-protocol` ([#60](https://github.com/Centameta/nixy-edge/pull/60), [#83](https://github.com/Centameta/nixy-edge/pull/83)).
- `Dockerfile` and `scripts/try.sh`: try nixy-edge in one container (a sensor swap, a circuit part swap and the S1 slice with its eight checks), built from the flake's new `try` shell ([#96](https://github.com/Centameta/nixy-edge/pull/96)).
- `docs/playground-engine-spike.md`: build spike that settles the in-browser engine path on `labwired-wasm`'s `WasmSimulator`, exercised against the RC reference (401 samples, max diff 1.11e-7 V vs native), with the Circuit Lab pattern as fallback ([#13](https://github.com/Centameta/nixy-edge/pull/13)).
- `docs/playground-session.md` and a reference `session.jsonl` fixture freeze the recorded-session format, and `examples/live-preview/` holds deterministic LabWired demo inputs for the browser Live Preview ([#15](https://github.com/Centameta/nixy-edge/pull/15), [#17](https://github.com/Centameta/nixy-edge/pull/17)).

### Removed

- `crates/sim-core` and `crates/playground-wasm` retired: their DC/RC solver and JSON/WASM facade duplicated LabWired's in-core analog engine and `labwired-wasm`; `crates/circuit-core` stays narrowed to the Circuit Netlist 1.0 JSON contract ([#10](https://github.com/Centameta/nixy-edge/pull/10), [#14](https://github.com/Centameta/nixy-edge/pull/14); [`docs/decisions.md`](docs/decisions.md) §9, [`docs/playground.md`](docs/playground.md) §4).

## [0.2.0] - 2026-12-20

### Added

- Wire protocol v2 `Ack` message with golden codec tests ([#6](https://github.com/Centameta/nixy-edge/pull/6)).
- Node simulator `node_id` and publish interval configurable via environment variables ([#4](https://github.com/Centameta/nixy-edge/pull/4)).
- Fleet server resolves dashboard assets from `NIXY_ROOT`/repo root and fails fast ([#5](https://github.com/Centameta/nixy-edge/pull/5)).
- Bench readiness/check-config/check-dashboard checks and shared `bench/lib.sh` harness ([#7](https://github.com/Centameta/nixy-edge/pull/7)).
- CI parity checks: `cargo xtask circuit-check`, `firmware-check`, `circuit-web` (commit `54ffe54b`).
- `examples/hello-claude.sh` smoke script ([#3](https://github.com/Centameta/nixy-edge/pull/3)).
- README: Rust-first fleet architecture alignment section ([#8](https://github.com/Centameta/nixy-edge/pull/8)).

### Changed

- Workspace version bumped to `0.2.0`.

[Unreleased]: https://github.com/Centameta/nixy-edge/compare/v0.3.0...HEAD
[0.3.0]: https://github.com/Centameta/nixy-edge/releases/tag/v0.3.0
[0.2.0]: https://github.com/Centameta/nixy-edge/releases/tag/v0.2.0
