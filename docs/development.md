# Development guide

From the repo root, enter the pinned environment with
`nix develop --no-update-lock-file`, or use Rustup with the checked-in
[`rust-toolchain.toml`](../rust-toolchain.toml) and install [Trunk](https://trunkrs.dev/)
for the dashboard build.

Run the same checks as [CI](../.github/workflows/ci.yml):

```sh
cargo fmt --all --check
cargo clippy --workspace --locked --all-targets -- -D warnings
cargo test --workspace --locked
cargo check --locked -p wire-protocol --target thumbv7em-none-eabihf
cargo check --locked -p wire-protocol --target wasm32-unknown-unknown
cargo clippy --locked -p stm32-node --features firmware --target thumbv7m-none-eabi --release -- -D warnings
cargo build --locked -p stm32-node --features firmware --target thumbv7m-none-eabi --release
cargo clippy --locked -p dashboard --target wasm32-unknown-unknown --features browser -- -D warnings
(cd apps/dashboard && trunk build --locked)
bash bench/check.sh --dashboard
bash bench/check-controller.sh
```

The codec checks cover embedded and browser targets. The separate STM32 build
links a real firmware ELF; run the [LabWired smoke test](../firmware/stm32-node/README.md#run-the-firmware-smoke-test)
locally to check modeled sensor input and UART telemetry. Trunk builds the
dashboard separately from the native bench.

## Running the headless Circuit Lab reference

This check needs no browser, gateway, or physical board. Use the same
[pinned LabWired checkout and CLI build](../firmware/stm32-node/README.md#run-the-firmware-smoke-test)
as the STM32 smoke test. From that checkout, build the RC reference firmware:

```sh
rustup target add thumbv7em-none-eabi
cargo build --locked -p rc-oscilloscope-lab --release --target thumbv7em-none-eabi
```

From the Nixy Edge root, point the Rust runner at that checkout and a new
output directory whose parent exists:

```sh
cargo run --locked -p circuit-lab-check -- /path/to/labwired target/circuit-rc
```

The runner checks LabWired's firmware assertions, including the 0.8–1.2 ms
RC rise-time window, and checks the exported voltage trace for ordered
charge/discharge at 100 µs intervals. Agents can use the runner exit status
and read `result.json`, `uart.log`, and `waveform.csv` in the output directory.
The eventual browser view should run the same model and compare against this
reference in simulation time. This is not a hardware accuracy check.

## Running the local bench

`bash bench/check.sh` builds and launches all three processes, verifies the
first two readings via HTTP using `curl`, then stops the processes. Pass
`--dashboard` after building the dashboard to check that its HTML is served.
Run one bench per machine at a time; the Zenoh router uses TCP port `17447`.

Build from the repository root:

```sh
cargo build --locked --bins
(cd apps/dashboard && trunk build --locked)
```

Then run these from the repository root in separate terminals:

1. `ZENOH_CONFIG=bench/gateway.json5 ./target/debug/edge-gateway`
2. `ZENOH_CONFIG=bench/client.json5 ./target/debug/fleet-server`
3. `ZENOH_CONFIG=bench/client.json5 ./target/debug/node-sim`

Open `http://127.0.0.1:8080/` for the live dashboard. Stop `node-sim` to
see the stale warning after five seconds, then restart it to resume the
live display. Use
`curl --fail http://127.0.0.1:8080/readings` for the raw API, which returns the
original 16-byte `node` and `record` IDs and `temperature_centi_c`. The
simulator starts its sequence again when restarted; the server keeps only
the latest 128 readings in memory. The bundled configurations bind to
loopback and are for local testing, not deployment.

If the browser refuses the connection after a successful smoke check, start
the manual bench above: the check uses a temporary HTTP port and stops its
processes at exit. Rust binaries do not reload on source changes. Rebuild and
restart the changed service; rebuild browser assets with Trunk and refresh
the browser for dashboard changes.

## Running the browser-controlled bench

After building the native binaries and dashboard as above, run
`./target/debug/bench-controller` from the repo root. Open
[Simulator](http://127.0.0.1:8081/simulator). All three managed processes start
OFF. Switch them ON and open the [managed dashboard](http://127.0.0.1:8081/dashboard).
This link redirects to the fleet server on port `8082`, which must be ON.
The manual bench still uses port `8080`; only the controller's own processes
appear in the simulator.

Try turning the fleet server OFF with the managed dashboard open. The
dashboard reports that the API is unavailable; the simulator remains
available. Turn the server ON and data resumes without restarting the other
two components. Turning the STM32 or gateway OFF leaves the dashboard up,
but telemetry becomes stale after five seconds without readings. The
dashboard reports telemetry freshness and API reachability; the simulator
reports local process state, not hardware health. OFF is abrupt process termination;
stopping the server clears in-memory readings.

The Gateway card controls the native gateway process, not an emulated
Raspberry Pi. Raspberry Pi is the first hardware target. The loopback bench
tests Zenoh forwarding, not hardware interfaces or radio behavior. It cannot
validate BLE, Zigbee, LoRa, or wired bus support.

Use Ctrl+C in the controller terminal to stop the controller and its managed
processes. `bash bench/check-controller.sh` uses the same managed ports
(`8081`, `8082`, and `17448`); stop the controller before running that test.
The check verifies that stopping the node or gateway makes telemetry stale
without clearing recent readings, and that restarting it restores live data.

## Adding a component

1. Use the component directory in the [monorepo layout](../README.md#monorepo-layout).
   Start with the first working behavior described in its README.
2. Add a `Cargo.toml` and register the component in the
   [root workspace](../Cargo.toml) when it has buildable code. Host definitions
   and empty source placeholders stay outside Cargo.
3. Keep target-specific dependencies in the packages that use them. Keep
   native workspace checks passing and add package-specific target checks
   when firmware or WASM packages land.

After the live-data bench, add durable gateway and server storage. Use the
[M1 acceptance criteria](architecture.md#milestones) to verify the whole path.

## Adding a sensor or gateway link

Follow the [link boundaries](architecture.md#sensor-links-and-gateway-uplinks).
For the first supported device on a new link:

1. Document the link's role, required hardware, framing and identity mapping,
   authentication or commissioning, and supported commands. Record limits
   that affect behavior, such as packet size, link rate, or sleep cycles.
2. Keep decoding in the adapter. Test known frames, malformed input, and
   retries or reconnects using captured non-sensitive frames or fixtures.
3. Keep the existing Zenoh bench passing. On hardware, cut the sensor link
   and gateway uplink separately: sensor-link loss stops new input; uplink
   loss should still allow collection and, once durable buffering lands,
   replay after recovery. Record which behavior was simulated and which
   was verified on the device.

## Preparing a field deployment

Complete the [deployment profile and evidence review](deployment-profiles.md#release-evidence)
before a field pilot or release. Record environmental limits, sensor workload
budgets, intended use, applicable requirements, and how each claim will be
verified. Do not treat bench or simulator results as hardware qualification.
