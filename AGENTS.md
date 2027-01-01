# AGENTS.md

## What this repo is

nixy-edge is Centameta's Rust-first edge telemetry platform: a simulated node
(`apps/node-sim`), a Zenoh edge gateway (`apps/edge-gateway`), an HTTP fleet
server (`apps/fleet-server`), a Leptos/WASM dashboard (`apps/dashboard`), a
local bench controller, shared crates, and STM32 Embassy firmware that runs in
LabWired. In the simulated slice (S1), the firmware's readings
reach the dashboard through a durable gateway spool (Turso) and fleet store
(SQLite), and injected faults are detected. A phone can take the gateway's
place (M3: `apps/mobile-gateway`, `apps/mobile-ui`), and signed updates roll out
to gateways directly or through a phone (M4: `apps/ota-agent`, `crates/ota`).
The M5 container slice (M5-1..M5-11) has landed: `crates/features`,
`crates/inference`, `apps/model-trainer`, signed `model` packages (`crates/ota`,
`cargo xtask model-package`), fleet-server advisory scoring with
`GET /advisories`, the dashboard advisory alerts panel, `node-sim --replay`,
and `bench/check-advisory.sh` / `bench/check-scale.sh`. M5-H1..M5-H3 (Pi
inference measurement, field telemetry capture, fleet canary rollout) remain
hardware-gated. Nothing has run on a real sensor board or Pi yet. Start with
`README.md`, `docs/sim-slice.md`, `docs/development.md`, and
`docs/architecture.md`.

The built stack is settled: Rust, Zenoh, SQLite and Leptos. A plan or roadmap
written before 2027 never overrules newer merged code or `docs/decisions.md`
(decision 16), even if it says that it does.

The entry point is `cargo xtask slice --clean`: it builds the whole chain from
a device description, runs it with injected faults, and checks it. Set
`NIXY_AGENT` (your profile) and `NIXY_TASK` (your card) so the run log names
you. `docs/sim-slice.md` explains the results and how to add a device. If your
client loaded the `nixy-edge` MCP server, its `run_slice` and `get_run` tools do
the same.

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

The full check list is in `docs/development.md`. CI
(`.github/workflows/ci.yml`) runs it on Linux only, split into parallel jobs:

- `rust`: format, clippy, tests, cross-target checks, firmware build.
- `simulation`: `cargo xtask circuit-check` and `firmware-check`.
- `bench`: dashboard build, every `bench/check*.sh` listed in the guide.
- `phone`: the mobile gateway checks with its 64-bit ARM build, in emulation.
- `android`: the mobile gateway inside Termux on an Android emulator.
- `slice`: the slice through `python3 bench/check-mcp.py`. Its eight checks and
  run log appear as a comment on the pull request.
- `circuit-web`: only when an input of the browser build changes, and on `main`.
- `check`: fails if any job above failed. Look at this one before merging.

A pull request that changes only Markdown skips everything but `check`. Before
pushing, run the quick checks for what you changed, plus the bench or `xtask`
check that covers it, and leave the full list to CI:

```sh
cargo fmt --all --check
cargo clippy --locked -p <crate> --all-targets -- -D warnings
cargo test --locked -p <crate>
```

`cargo xtask circuit-check` / `firmware-check` write fresh artifacts under
`target/simulation-runs/`; inspect that run's `result.json`, `uart.log`, and
`waveform.csv`. The checks validate modeled scenarios, not physical hardware.

## Quality checks (before calling work done)

`python3 scripts/quality.py` runs the eight checks in `QUALITY.md`; the
`Quality` workflow runs it on every code PR. Before you call a card done:

- Run the checks that cover your change (`--only tests panics`, for example)
  and make sure the `Quality` job is green, not only `check`.
- Gates (tests, dependencies, secrets, simulator) must pass. Ratchets
  (coverage, unsafe, panics, complexity) must not get worse than
  `quality/baseline.json`. After an improvement, run `--update-baseline` and
  commit the file.
- Never delete or weaken tests, add `#[allow]`, allowlist a secret or ignore an
  advisory to make a check pass. If a check is wrong, fix the check in its own
  PR and say why.
- Never write that nixy-edge is certified, compliant or safe for real
  vehicles; these checks do not show that.

## Versions

- The version is `[workspace.package].version` in the root `Cargo.toml`, with
  `Cargo.lock` in step. `crates/circuit-core` keeps its own. Wire messages and
  the circuit netlist have their own version numbers and never follow this one.
- A change that someone running or building on nixy-edge would notice adds an
  entry under `[Unreleased]` in `CHANGELOG.md`, in the same pull request. Say
  what changed for them and link the pull request. Tests, CI, refactors and
  internal documents need none.
- A release is due 7 days after the last one if `[Unreleased]` holds anything,
  and at once for a security fix. At most one ordinary release a week.
- Next number while at 0.x: a patch if every entry is `Fixed` or `Security` and
  none is `**Breaking:**`, a minor otherwise. Start an entry with `**Breaking:**` when a wire message,
  the netlist schema, an HTTP API or a configuration key changes in a way that
  needs a step from the user, and give that step. 1.0.0 is the owner's decision.
- A release pull request `chore(release): vX.Y.Z` changes only the version,
  `Cargo.lock` and the changelog with its compare links. After the merge, the annotated tag `vX.Y.Z`
  goes on that commit and is pushed, with a GitHub release whose text is the changelog
  section. Never move or reuse a tag.
- The release text says what was checked only in a simulator, an emulator or
  containers. Anything about hardware needs a hardware result.

## Evidence packs

`python3 scripts/evidence_pack.py <component> --check` builds an evidence pack
(requirements linked to tests, hazards, limits, coverage, SBOM) from real runs;
records live in `docs/evidence/`, and the `Evidence` workflow runs it. When you
change a component that has records, keep its requirement-to-test links true:
if you rename, remove or add a test, update the `:tests:` lists in the same PR.
Never set `:reviewed_by:` to a person's name yourself. See
`docs/evidence/README.md`.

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

- `apps/` — `node-sim`, `labwired-node`, `edge-gateway`, `fleet-server`,
  `dashboard`, `bench-controller`, `mobile-gateway`, `mobile-ui`, `ota-agent`,
  `model-trainer`
- `crates/` — `circuit-core`, `device-description`, `features`, `inference`,
  `node-faults`, `ota`, `storage`, `wire-protocol`
- `devices/` — device descriptions, the input of `cargo xtask slice`
- `firmware/` — `stm32-node` (Embassy firmware and LabWired smoke test) and
  `stm32-bootloader` (Embassy Boot layout, compiled only)
- `hosts/` — `rpi/` (deployment notes, OTA root/systemd, and M4/M5
  hardware-gated evidence sections), `ubuntu/`, and `mobile/`
- `bench/` — Zenoh configs, shared helpers (`lib.sh`), the bench checks
  (`check*.sh`, including M5 `check-advisory.sh` and `check-scale.sh`),
  analytics fixtures (`fixtures/analytics/`), and the fault scenario
  (`faults.yaml`)
- `xtask/` — cross-workspace checks (`cargo xtask ...`)
- `third_party/labwired/` — vendored LabWired subtree with its own lockfile
- `docs/` — `development.md`, `architecture.md`, `decisions.md`,
  `deployment-profiles.md`

## Do not touch

- `third_party/labwired/` — git subtree with its own Cargo workspace. Update
  only via `git subtree merge --prefix=third_party/labwired --squash` on an
  update branch as `docs/development.md` describes; keep Nixy Edge scenarios
  and UI outside it. It comes from `Centameta/labwired`, whose `main` is an
  exact copy of the original: never commit there. Our own engine changes go on
  that repository's `centameta` branch.
- `target/`, `apps/dashboard/dist/`, `result*` — build output.
- `bench/*.json5` loopback ports are shared by the harness: run one bench per
  machine at a time (Zenoh router TCP `17447`/`17448`; ports
  `8080`/`8081`/`8082`).
- Do not treat bench or simulator results as hardware qualification.

## Working with other agents

Several agents work on this repository through one GitHub account, so the branch
name is what shows whose work it is.

- Branches: `task/<card-id>-<slug>` for Hermes, `claude/<topic>` for Claude, and
  `<agent>/<topic>` for any other agent. Use a new name for every PR, cut from
  the newest `main`. Deleting a branch closes the open PR on it, so a reused
  name can close the wrong one.
- Push to, merge, close or delete only your own agent's branches and PRs, unless
  the user asks. This includes cleaning up old branches.
- Before you start, look at the open PRs and the files they change. Do not start
  work that one already does, and wait if one changes the same files. Push your
  branch early, so that others see it.
- Use your own worktree or clone for each task. Never share a checkout.
- Keep edits small and late in files that many PRs change: this file,
  `Cargo.toml`, `Cargo.lock`, `.github/workflows/`, `docs/development.md`,
  `docs/architecture.md` and `quality/baseline.json`.
- One task, one branch, one PR. The PR title becomes the commit on `main`:
  `type(area): what changed (card)`, for example
  `fix(ota-agent): keep the old package after a failed check (M4-5)`. Types:
  `feat`, `fix`, `docs`, `test`, `refactor`, `ci`, `chore`.
- To take in a newer `main`, merge it into your branch. Never force-push.
- Merge with squash (a LabWired update: with a merge commit), and only when `check` and `quality` have finished and are
  green on the last commit. A PR that changes only Markdown skips `quality`.
  Local checks do not replace them while GitHub Actions works.
- Put what the next agent needs in the PR: why, how it was checked, what was not
  tested, and what is left.

Centameta's own agents also follow the engineering standards in their
`docs/standards/` folder.
