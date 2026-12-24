const assert = require("node:assert/strict");
const { createHash } = require("node:crypto");
const { readFileSync } = require("node:fs");
const { resolve } = require("node:path");

assert.equal(process.argv.length, 5, "usage: node capture.cjs LABWIRED_NODE_JS RC_FIRMWARE_ELF NATIVE_WAVEFORM_CSV");
const { WasmSimulator } = require(resolve(process.argv[2]));
const root = resolve(__dirname, "../../third_party/labwired");
const bytes = (path) => readFileSync(resolve(root, path));
const text = (path) => bytes(path).toString("utf8");
const system = "configs/systems/esp32c3-devkit.yaml";
const chip = "configs/chips/esp32c3.yaml";
const firmware = "crates/wasm/tests/fixtures/esp32c3-hello-world-flash.bin";
const flash = bytes(firmware);
const digest = createHash("sha256").update(flash).digest("hex");
assert.equal(digest, "497778a2110a8165350c133b653701af230aecf7f92d55e414a62df583a2e229");

const manifest = text(system);
const led = manifest.match(/id: "status_led"\s+kind: "led"\s+peripheral: "gpio"\s+pin: (\d+)/);
assert(led, "expected ESP32-C3 status LED connection");
const sim = WasmSimulator.new_from_config(manifest, text(chip), new Uint8Array(), {
  esp32c3_irom: bytes("crates/core/roms/esp32c3/esp32c3_rom.bin"),
  esp32c3_drom: bytes("crates/core/roms/esp32c3/esp32c3_drom.bin"),
  esp32c3_flash: flash,
  labwired_esp32c3_flash_fast_start: new Uint8Array(),
});
sim.set_peripheral_tick_interval(sim.recommended_tick_interval());
sim.set_idle_fast_forward_enabled(true);
const uart = [];
const decoder = new TextDecoder();
let serial = "";
for (let cycles = 1_000_000; cycles <= 60_000_000; cycles += 1_000_000) {
  sim.step(1_000_000);
  const chunk = decoder.decode(sim.drain_uart_output(), { stream: true });
  if (chunk) uart.push({ cycles, text: chunk });
  serial += chunk;
  if (serial.includes("Hello world!")) break;
}
assert(serial.includes("Calling app_main()") && serial.includes("Hello world!"), serial);
const gaps = sim.fidelity_gaps().map(({ kind, detail }) => ({ kind, detail }));
sim.free();

const analog = WasmSimulator.new_from_config(
  text("examples/rc-oscilloscope-lab/system.yaml"),
  text("configs/chips/stm32f401.yaml"),
  readFileSync(process.argv[3]),
  undefined,
);
for (let i = 0; i < 40; i++) analog.step_batch(84_000);
const trace = analog.analog_trace_snapshot(0);
assert.equal(trace.channels[0].name, "rc.v_out");
assert.equal(trace.dropped, 0);
assert.equal(trace.samples.length, 401);
assert.equal(trace.samples.at(-1).time_ns, 40_000_000);
assert(Math.abs(trace.samples.at(-1).values[0] - 3.277362108) < 0.000001);
const native = new Map(readFileSync(process.argv[4], "utf8").trim().split(/\r?\n/).slice(1)
  .map(line => line.split(",").map(Number)));
const max_error_volts = Math.max(...trace.samples.map(({ time_ns, values }) => {
  assert(native.has(time_ns), `Missing native sample at ${time_ns} ns`);
  return Math.abs(native.get(time_ns) - values[0]);
}));
assert(max_error_volts <= 0.000001, `Native waveform error: ${max_error_volts} V`);
analog.free();

const telemetry = [2184, 2201, 2223].map((temperature_centi_c, i) => ({
  node: Array(16).fill(1),
  record: Array(16).fill(i + 1),
  temperature_centi_c,
}));
console.log(JSON.stringify({
  engine: "LabWired 0.26.0 @ 4b5288d",
  fixture: "esp32c3-hello-world-flash.bin",
  firmware_sha256: digest,
  board: "ESP32-C3 DevKit",
  manifest: system,
  node_log: [
    { components: ["ESP32-C3 DevKit"], connections: [], uart_chunks: 0, passed: false },
    ...uart.map((_, i) => ({
      ...(i === 0 && {
        components: ["ESP32-C3 DevKit", "Status LED"],
        connections: [{ from: "ESP32-C3 DevKit", to: "Status LED", signal: `GPIO ${led[1]}` }],
      }),
      uart_chunks: i + 1,
      passed: i === uart.length - 1,
    })),
  ],
  edge_log: [
    { stage: 1, telemetry_count: 0 },
    { stage: 2, telemetry_count: 0 },
    ...telemetry.map((_, i) => ({ stage: 2, telemetry_count: i + 1 })),
  ],
  fidelity: "Smoke-tested",
  gaps,
  uart,
  analog: {
    fixture: "STM32F401 RC oscilloscope lab",
    channel: trace.channels[0].name,
    native_comparison: { samples: trace.samples.length, max_error_volts },
    samples: trace.samples.map(({ time_ns, values }) => [time_ns / 1e6, values[0]]),
  },
  edge_config: {
    serial_source: "labwired:esp32c3/uart0",
    broker: "simulated-broker:1883",
    topic: "bench/gateway/telemetry",
  },
  telemetry,
}));
