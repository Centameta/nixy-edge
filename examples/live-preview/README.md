# Live Preview demo inputs

`demo.json` is a deterministic replay capture from vendored LabWired
`0.26.0 @ 4b5288d`. It contains no firmware or ROM images. The ESP32-C3
DevKit UART capture uses the fast-start route and passes when IDF reaches
`app_main` and prints `Hello world!`. The fidelity label applies to that
smoke test, not to hardware parity. The analog waveform is a separate
STM32F401 RC lab reference, not an ESP32-C3 signal. Simulated Nix/MQTT
telemetry is separate from both LabWired traces and uses fleet-server's
`Reading` JSON shape.

From the repository root, build the Node WASM bundle and RC firmware
as described in [the engine spike](../../docs/playground-engine-spike.md).
Then record and verify:

```sh
cargo xtask circuit-check
# Set CIRCUIT_CHECK_RUN to the output directory printed by circuit-check.
node examples/live-preview/capture.cjs \
  target/wasm-spike/node/labwired_wasm.js \
  target/labwired-build/thumbv7em-none-eabi/release/rc-oscilloscope-lab \
  "${CIRCUIT_CHECK_RUN:?set to the native run directory}/waveform.csv" \
  > examples/live-preview/demo.json
cargo test --locked -p fleet-server preview_fixture_uses_fleet_history_readings
```

Capture checks all 401 timestamps against the native run with a maximum
1 µV error. The JSON includes separate node and edge command logs and the
manifest-derived circuit projection.

The site ships a local copy of `demo.json` from this branch; synchronize it
when changing the capture. The site does not contact this repository at runtime.
