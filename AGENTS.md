# AGENTS.md

## What this repo is

nixy-edge is Centameta's Rust-first edge telemetry platform: a simulated node
(`apps/node-sim`), a Zenoh edge gateway (`apps/edge-gateway`), an HTTP fleet
server (`apps/fleet-server`), a Leptos/WASM dashboard (`apps/dashboard`), a
local bench controller, shared crates (`circuit-core`, `sim-core`,
`wire-protocol`, `playground-wasm`), and an STM32 Embassy firmware smoke
target. Current status is a local live-data bench; storage is in memory. Start
with `README.md`, `docs/development.md`, and `docs/architecture.md`.

## Setup, build, run

- Pinned environment: `nix develop --no-update-lock-file` (flake), or Rustup
  with `rust-toolchain.toml` (`1.98.1`, targets listed there) plus `trunk`
  for the dashboard.
- Build: `cargo build --locked --bins` and
  `(cd apps/dashboard && trunk build --locked)`.
- Local bench (three terminals from repo root, then open
  `http://127.0.0.1:8080/`):
  1. `ZENOH_CONFIG=bench/gateway.json5 ./target/debug/edge-gateway`
  2. `ZENOH_CONFIG=bench/client.json5 ./target/debug/fleet-server`
  3. `ZENOH_CONFIG=bench/client.json5 ./target/debug/node-sim`
- Browser-controlled bench: `./target/debug/bench-controller`, open
  `http://127.0.0.1:8081/simulator`.
- Circuit Lab browser build: `cargo xtask circuit-web`, then serve
  `target/circuit-web` with `python3 -m http.server 8090 --bind 127.0.0.1`.

## Tests and linters

The full check list (mirrors `.github/workflows/ci.yml`) is in
`docs/development.md`:

```sh
cargo fmt --all --check
cargo clippy --workspace --locked --all-targets -- -D warnings
cargo test --workspace --locked
cargo check --locked -p wire-protocol --target thumbv7em-none-eabihf
cargo check --locked -p wire-protocol --target wasm32-unknown-unknown
cargo check --locked -p playground-wasm --target wasm32-unknown-unknown
cargo clippy --locked -p stm32-node --features firmware --target thumbv7m-none-eabi --release -- -D warnings
cargo build --locked -p stm32-node --features firmware --target thumbv7m-none-eabi --release
cargo clippy --locked -p dashboard --target wasm32-unknown-unknown --features browser -- -D warnings
(cd apps/dashboard && trunk build --locked)
cargo xtask circuit-check
cargo xtask firmware-check
cargo xtask circuit-web
bash bench/check.sh --dashboard
bash bench/check-controller.sh
```

`cargo xtask circuit-check` / `firmware-check` write fresh artifacts under
`target/simulation-runs/`; inspect that run's `result.json`, `uart.log`, and
`waveform.csv`. The checks validate modeled scenarios, not physical hardware.

## Code style and conventions

- Workspace lints in `Cargo.toml`: `unsafe_code = "forbid"`,
  `missing_docs = "warn"`; edition 2024, `rust-version = "1.98"`.
- All dependencies are pinned in `Cargo.lock`; use `--locked` in checks.
- Add new buildable components to the root `Cargo.toml` workspace members
  (`docs/development.md` "Adding a component").
- Keep simulation results, local telemetry results, and physical hardware
  measurements separate in reports.
- Never commit directly to `main`; branch and open a PR.

## Key files and folders

- `apps/` — `node-sim`, `edge-gateway`, `fleet-server`, `dashboard`,
  `bench-controller`; `apps/model-trainer/` is a placeholder (README + `src/`,
  no `Cargo.toml`, not a workspace member)
- `crates/` — `circuit-core`, `sim-core`, `wire-protocol`, `playground-wasm`;
  `crates/storage`, `crates/features`, `crates/inference` are placeholders
  (README + `src/`, no `Cargo.toml`, not workspace members)
- `firmware/stm32-node/` — Embassy firmware and LabWired smoke test
- `hosts/` — `rpi/` and `ubuntu/` deployment definitions
- `bench/` — Zenoh configs and bench harness (`check.sh`,
  `check-config.sh`, `check-controller.sh`, `check-readiness.sh`)
- `xtask/` — cross-workspace checks (`cargo xtask ...`)
- `third_party/labwired/` — vendored LabWired subtree with its own lockfile
- `docs/` — `development.md`, `architecture.md`, `decisions.md`,
  `deployment-profiles.md`

## Do not touch

- `third_party/labwired/` — git subtree with its own Cargo workspace. Update
  only via `git subtree merge --prefix=third_party/labwired --squash` on an
  update branch as `docs/development.md` describes; keep Nixy Edge scenarios
  and UI outside it.
- `target/`, `apps/dashboard/dist/`, `result*` — build output.
- `bench/*.json5` loopback ports are shared by the harness: run one bench per
  machine at a time (Zenoh router TCP `17447`/`17448`; ports
  `8080`/`8081`/`8082`).
- Do not treat bench or simulator results as hardware qualification.

## Engineering standards

Follow the Centameta engineering standards and agent best practices in the
Hermes reference folder (Google Drive `Hermes/reference/`):
`engineering-standards.md` and `agent-best-practices.md`.
