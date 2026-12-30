# Changelog

All notable changes to nixy-edge are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed

- The workspace `license` field now says `Apache-2.0`, matching `LICENSE`; it said `MIT` before.

### Added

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
