# Changelog

All notable changes to nixy-edge are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Fixed

- A rejected update offer no longer raises the lowest version a device accepts, so one bad message cannot block later updates ([#117](https://github.com/Centameta/nixy-edge/pull/117)).
- Rollouts survive an agent restart, a download longer than the heartbeat timeout and an old failure that is reported again ([#118](https://github.com/Centameta/nixy-edge/pull/118)).
- A phone delivery is retried when the device is busy, and one unreachable device no longer blocks the others ([#121](https://github.com/Centameta/nixy-edge/pull/121)).
- A node gets its settings back after a restart, and a node that never reports is flagged ([#122](https://github.com/Centameta/nixy-edge/pull/122)).
- The node firmware receives settings by interrupt and keeps its boot prefix through a power cut; tested in the simulator only ([#120](https://github.com/Centameta/nixy-edge/pull/120)).
- The local web servers refuse requests from other sites, and the phone app shows the gateway's current page ([#124](https://github.com/Centameta/nixy-edge/pull/124)).

### Changed

- LabWired is now `0.28.0` (`Centameta/labwired` commit `99de6d33f70d955c938ddfaa5326261c7945d159`), up from `0.26.0`. `docs/development.md` says how to update it and where our own engine changes go.
- The workspace `license` field now says `Apache-2.0`, matching `LICENSE`; it said `MIT` before.
- Development builds keep line numbers but no other debugging data, and packages from outside the workspace build without incremental files, so `target/` is less than half the size. For a debugger, build with `--profile debugging`.
- Older roadmaps no longer overrule the built stack (Rust, Zenoh, SQLite, Leptos); see decision 16 in `docs/decisions.md`.

### Added

- Local pre-commit hooks (`.pre-commit-config.yaml`): `cargo fmt --all --check` and the CI clippy command (`cargo clippy --workspace --locked --all-targets -- -D warnings`) run on commit and push. Install with `pre-commit install --hook-type pre-commit --hook-type pre-push` or `helpers/scripts/install_hooks.sh --repo <path>` from `agent_tracker`.
- A paused rollout can be resumed or cancelled ([#123](https://github.com/Centameta/nixy-edge/pull/123)), and the update agent can restart the gateway after an update ([#126](https://github.com/Centameta/nixy-edge/pull/126)).
- M5, in progress: advisory store and row caps, `crates/features`, `crates/inference`, the `model-trainer` commands, signed model packages and dataset replay ([#109](https://github.com/Centameta/nixy-edge/pull/109) to [#114](https://github.com/Centameta/nixy-edge/pull/114), [#119](https://github.com/Centameta/nixy-edge/pull/119)).
- M4, signed updates: `crates/ota`, `apps/ota-agent`, canary rollouts, delivery through the phone and the `stm32-bootloader` evaluation ([#77](https://github.com/Centameta/nixy-edge/pull/77) to [#107](https://github.com/Centameta/nixy-edge/pull/107)). Checked in containers and the simulator only.
- M3, phone gateway: `apps/mobile-gateway` and `apps/mobile-ui` with offline readings, upload, deduplication and settings ([#57](https://github.com/Centameta/nixy-edge/pull/57) to [#76](https://github.com/Centameta/nixy-edge/pull/76)). Checked on an Android emulator, not on a phone.
- Simulated slice S1: `cargo xtask slice --clean` runs the node firmware through to the dashboard, injects faults and checks that they are detected; with device descriptions, a sensor swap, a circuit part swap, an MCP server and firmware debugging ([#40](https://github.com/Centameta/nixy-edge/pull/40) to [#93](https://github.com/Centameta/nixy-edge/pull/93)).
- Quality checks with a scorecard, and an evidence pack for `wire-protocol` ([#60](https://github.com/Centameta/nixy-edge/pull/60), [#83](https://github.com/Centameta/nixy-edge/pull/83)).
- `Dockerfile` and `scripts/try.sh`: try nixy-edge in one container (a sensor swap, a circuit part swap and the S1 slice with its eight checks), built from the flake's new `try` shell.
- `docs/playground-engine-spike.md`: build spike that settles the in-browser engine path on `labwired-wasm`'s `WasmSimulator`, exercised against the RC reference (401 samples, max diff 1.11e-7 V vs native), with the Circuit Lab pattern as fallback.

### Removed

- `crates/sim-core` and `crates/playground-wasm` retired: their DC/RC solver and JSON/WASM facade duplicated LabWired's in-core analog engine and `labwired-wasm`; `crates/circuit-core` stays narrowed to the Circuit Netlist 1.0 JSON contract ([`docs/decisions.md`](docs/decisions.md) §9, [`docs/playground.md`](docs/playground.md) §4).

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

[Unreleased]: https://github.com/Centameta/nixy-edge/compare/v0.2.0...HEAD
[0.2.0]: https://github.com/Centameta/nixy-edge/releases/tag/v0.2.0
