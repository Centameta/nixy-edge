# Playground engine spike: `labwired-wasm` vs the Circuit Lab pattern

Status: **settled** · Spike run 2026-12-23 on base `ac97bd71` · Subtree
`third_party/labwired` 0.26.0 (`4b5288d`)

`docs/playground.md` §8.3 left the in-browser engine path open between
`labwired-wasm` (`WasmSimulator`, `WasmWorld`) and the Circuit Lab pattern
(path-depend on `labwired-core` + `labwired-config` + `labwired-loader`,
compile with Trunk). This note records the bounded build spike that settles it.

## Result

**Use `labwired-wasm`'s `WasmSimulator`, built with
`wasm-pack --target web --release` and pinned to the in-tree subtree commit.**

The Circuit Lab pattern is the fallback if a subtree update breaks the JS
surface or if `wasm-pack`/`wasm-bindgen` cannot be provisioned on the build
machine.

## Candidate A — `labwired-wasm`

Crate: `third_party/labwired/crates/wasm` (`cdylib`, `publish = false`,
excluded from the nixy-edge workspace, version 0.26.0).

### Build

```sh
cd third_party/labwired
export CARGO_TARGET_DIR="$(git rev-parse --show-toplevel)/target/labwired-wasm-spike"
wasm-pack build crates/wasm --target nodejs --release --out-dir ../../../../target/wasm-spike/node
wasm-pack build crates/wasm --target web    --release --out-dir ../../../../target/wasm-spike/web
```

- Cold release compile: 13m23s (shared host). wasm-bindgen + wasm-opt per
  target: 1m11s (nodejs), 1m09s (web); a second run reuses the cargo target.
- `CARGO_TARGET_DIR` and `--out-dir` both point outside the subtree, so
  `third_party/labwired/Cargo.lock` (sha256 `6e603c4d…`) and `git status` are
  unchanged.
- **Blocker hit:** `--mode no-install` fails with
  `Error: Not able to find or install a local wasm-bindgen.` because the
  subtree lock pins `wasm-bindgen` 0.2.121 while the image ships CLI 0.2.130.
  Dropping `--mode no-install` lets wasm-pack download 0.2.121 from GitHub —
  the build machine needs network access (or a preinstalled 0.2.121).
- Optimization is not default wasm-pack: `crates/wasm/Cargo.toml` metadata
  runs `wasm-opt -Oz --strip-debug --strip-producers --enable-bulk-memory
  --enable-simd --enable-nontrapping-float-to-int`; the wasm target features
  come from `third_party/labwired/.cargo/config.toml`.
- **Trunk wiring: none.** wasm-pack emits an ES module plus wasm binary; the
  page imports `init` and `WasmSimulator` from the generated JS. No Cargo path
  dependency in the page and no Rust build of the site.

### Output size (release, debug stripped)

| Target | File | Bytes |
| --- | --- | --- |
| web | `labwired_wasm_bg.wasm` | 20,938,612 (20.0 MiB) |
| web | `labwired_wasm.js` | 190,080 |
| web | `labwired_wasm.d.ts` | 105,370 |
| nodejs | `labwired_wasm_bg.wasm` | 20,938,612 |
| nodejs | `labwired_wasm.js` | 187,531 |

20.0 MiB is under the 25 MiB per-file limit named in `crates/wasm/Cargo.toml`,
but it is larger than the Circuit Lab bundle (15.8 MiB) — the crate also
compiles gdbstub, ESP32 paths, Flex, the ngspice callback and snapshot tools.

### JS surface

Generated `labwired_wasm.d.ts` from the nodejs build: 6 classes —
`WasmSimulator` (142 methods), `WasmWorld` (48), `WasmFlexRuntime` (32),
`WasmFlexTestRun` (5), `AirBus` (13), `WireBus` (2) — and 11 free functions.

The calls the prototype needs are all present:

| Need | Export |
| --- | --- |
| construct | `WasmSimulator.new_from_config(system_yaml, chip_yaml, firmware: Uint8Array, blobs: any)` (pass `undefined` for STM32) |
| legacy construct | `new WasmSimulator(firmware)` — **hardcoded STM32F107** (128K flash, 20K RAM); not usable for the RC STM32F401 lab |
| step | `step_batch(max_cycles: number): number`, `step(cycles)` |
| analog channels | `analog_channels(): any` → `[{name, unit}]` |
| analog trace | `analog_trace_snapshot(cursor: number): any` → `{channels, samples:[{time_ns, values}], next_cursor, dropped}`; `analog_series()` |
| fidelity | `fidelity_gaps(): any` → `[{kind, address, first_pc, count, detail}]` (non-draining; reset per constructor) |
| snapshots | `snapshot_save(label?)`, `snapshot_list()`, `snapshot_restore(id)`, `snapshot_unavailable_reason()`, `apply_runtime_snapshot(bytes)`, `take_runtime_snapshot()` |

`WasmWorld` (`new_from_resolved(environment_yaml, nodes)`) is the multi-node
wrapper and also exposes analog trace/snapshot; the single-board RC reference
does not need it.

### Stability of the JS surface

Not a documented contract: `publish = false`, version tied to the workspace
(0.26.0), no upstream UI in the repository, and the JS ABI exists only as
generated wasm-bindgen output. `CHANGELOG.md` shows the surface moving —
`WasmGdbEventLoop` was removed and `gdb_process_packet` now returns an empty
packet; `set_cosim_signal`, `supply_status`, `snapshot_*` and
`apply_runtime_snapshot` were added in this line of releases. Treat it as
**pinned to the subtree commit**: re-vendor on every subtree update and rerun
the smoke script below. That is acceptable because the page and the engine
ship from the same repository.

### Exercise against the RC reference

The nodejs build was run with Node 26.15.1 from
`/tmp/scratch/exercise_wasm_sim.cjs` (appendix):

```sh
node /tmp/scratch/exercise_wasm_sim.cjs \
  target/simulation-runs/circuit-check-1798012915412336535-61822/waveform.csv
```

Result:

```json
{
  "channels": [{"name": "rc.v_out", "unit": "V"}],
  "batches": 40,
  "cycles": 3360000,
  "sample_count": 401,
  "samples_up_to_40ms": 401,
  "first_sample": [0, 0],
  "last_sample": [40000000, 3.277362108230591],
  "dropped": 0,
  "fidelity_gaps": [
    {"kind": "unpowered_rail_assumed", "address": "0x0", "first_pc": "0x0", "count": 1,
     "detail": "no power net drives the MCU (board.power.vdd_volts is not routed); VDD assumed an ideal 3.3 V rail, so power-on and brown-out reset are not simulated"}
  ],
  "elapsed_ms": 2701
}
```

Against the native `cargo xtask circuit-check` `waveform.csv` (477 samples —
the native run steps 4,000,000 cycles to 47.6 ms): 401 timestamps matched,
0 missing, **max abs diff 1.11e-7 V**, 0 samples over 1 µV. The worst sample
(7 ms: wasm 2.8489348888397217 vs native 2.848935) is the CSV's printed
rounding, not a solver difference.

## Candidate B — Circuit Lab pattern

Files: `apps/dashboard/src/circuit_lab.rs`, `apps/dashboard/circuit-lab.html`,
feature `circuit-lab` in `apps/dashboard/Cargo.toml` path-depending on
`third_party/labwired/crates/{config,core,loader}`.

### Build

```sh
cargo xtask circuit-web
```

`xtask` builds `rc-oscilloscope-lab` for `thumbv7em-none-eabi` into
`target/labwired-build`, then runs `trunk build --release --locked
--public-url ./ --dist target/circuit-web circuit-lab.html` with
`NIXY_RC_FIRMWARE` set.

- Wall time: 9m34s cold (8m13s release compile of `labwired-core` for wasm32
  plus `dashboard`; the rest is Trunk + wasm-bindgen).
- Trunk wiring: `<link data-trunk rel="rust" data-bin="circuit-lab"
  data-cargo-features="circuit-lab">`.

### Output size

| File | Bytes |
| --- | --- |
| `circuit-lab-*_bg.wasm` | 16,583,082 (15.8 MiB) |
| `circuit-lab-*.js` | 30,993 |
| `index.html` | 1,140 |
| `style-*.css` | 2,018 |

### JS surface and fit for the page

There is no JS ABI: the page is Rust compiled into the same WASM and calls the
typed `labwired_core` API (`Machine`, `CosimSession::advance_budget`,
`Machine::analog_trace_snapshot`). That removes ABI risk but makes the board
text and firmware **build-time constants** — `include_str!` for the system and
chip YAML and `include_bytes!(env!("NIXY_RC_FIRMWARE"))` for the ELF — so the
page cannot run a session's `file` records without rebuilding the site. It
also does not expose `fidelity_gaps()` today (the data is available from
`labwired_core::fidelity::report().to_gaps()`; surfacing it is a small Rust
addition).

### Exercise

- Native `cargo xtask circuit-check` on this tree: PASS 5/5 checks, 4,000,000
  steps, 1.63 s, 477-sample `waveform.csv` — same engine the page embeds.
- Headless browser probe of the freshly built `target/circuit-web` (served on
  `127.0.0.1:8093`): page title "Nixy Edge Circuit Lab", state `Ready`,
  buttons `Run/Pause/Reset`; after clicking Run the state went `Running` with
  no error and the trace advanced 0 → 7.8 ms (79 samples) at 40 s and
  10.4 ms (105 samples) at 130 s. The 40 ms run did **not** finish inside the
  130 s probe — headless timer throttling in this container, not a build
  failure. The full browser 40 ms parity check (401 samples, ≤1 µV) is
  documented in `docs/development.md` and was not re-measured here.

## Recommendation

1. **Chosen path:** `labwired-wasm` `WasmSimulator` from
   `wasm-pack build crates/wasm --target web --release`, pinned to the subtree
   commit and vendored as prebuilt `labwired_wasm.js` + `labwired_wasm_bg.wasm`
   (not built by the site's CI). It takes the board YAML and firmware bytes at
   runtime, which is what a `session.jsonl`-driven page needs, and it exposes
   the analog trace/snapshot and `fidelity_gaps` calls the prototype shows.
2. **Fallback:** the Circuit Lab pattern (path-depend on `labwired-core` +
   `labwired-config` + `labwired-loader`, build with Trunk) if the JS surface
   breaks on a subtree update or `wasm-pack` cannot fetch the pinned
   `wasm-bindgen`. It then needs a Rust-side `fidelity_gaps()` export and a
   way to feed session text (or the page accepts a build-time scenario).
3. **What the page must call** (verified against the built engine):
   - `import init, { WasmSimulator } from './labwired_wasm.js'; await init();`
   - `const sim = WasmSimulator.new_from_config(systemYaml, chipYaml, new Uint8Array(firmware), undefined);`
   - loop `sim.step_batch(84_000)` (cycles; 1 ms at 84 MHz) and after each
     batch `const batch = sim.analog_trace_snapshot(cursor); cursor = batch.next_cursor;`
   - read `batch.channels` (`[{name, unit}]`, e.g. `rc.v_out` V),
     `batch.samples` (`[{time_ns, values}]`), `batch.dropped` (mark a gap when
     non-zero)
   - `sim.fidelity_gaps()` for the gaps list; `sim.free()` when resetting
   - do **not** use `new WasmSimulator(firmware)` (STM32F107 hardcoded)
4. **Guard on subtree updates:** rebuild the pkg and rerun the appendix script
   against `cargo xtask circuit-check`'s `waveform.csv`; expect 401 samples at
   100 µs and ≤1 µV per sample.

## Appendix — exercise script

Run from the nixy-edge root after `cargo xtask circuit-check` and the wasm-pack
build above (`node exercise_wasm_sim.cjs <waveform.csv>`):

```js
// Exercise labwired-wasm (wasm-pack --target nodejs) against the RC reference.
const fs = require('node:fs');
const path = require('node:path');

const root = process.cwd(); // run it from the repository root
const pkg = require(path.join(root, 'target/wasm-spike/node/labwired_wasm.js'));

const systemYaml = fs.readFileSync(
  path.join(root, 'third_party/labwired/examples/rc-oscilloscope-lab/system.yaml'), 'utf8');
const chipYaml = fs.readFileSync(
  path.join(root, 'third_party/labwired/configs/chips/stm32f401.yaml'), 'utf8');
const firmware = fs.readFileSync(
  path.join(root, 'target/labwired-build/thumbv7em-none-eabi/release/rc-oscilloscope-lab'));
const nativeCsvPath = process.argv[2];

const END_NS = 40_000_000;
const started = Date.now();
const sim = pkg.WasmSimulator.new_from_config(systemYaml, chipYaml, new Uint8Array(firmware), undefined);
const channels = sim.analog_channels();

let cursor = 0, dropped = 0, cycles = 0, batches = 0;
const samples = [];
for (let i = 0; i < 400; i++) {
  const stepped = sim.step_batch(84_000); // 1 ms of cycles at 84 MHz
  cycles += stepped;
  const trace = sim.analog_trace_snapshot(cursor);
  batches++;
  cursor = trace.next_cursor;
  dropped = trace.dropped;
  for (const sample of trace.samples) samples.push([sample.time_ns, sample.values[0]]);
  if (samples.length && samples[samples.length - 1][0] >= END_NS) break;
  if (stepped === 0 && i > 0) break;
}
const gaps = sim.fidelity_gaps();
const within = samples.filter(([t]) => t <= END_NS);
console.log(JSON.stringify({
  channels, batches, cycles, sample_count: samples.length,
  samples_up_to_40ms: within.length, first_sample: samples[0],
  last_sample: samples[samples.length - 1], dropped, fidelity_gaps: gaps,
  elapsed_ms: Date.now() - started,
}, null, 2));

if (nativeCsvPath) {
  const lines = fs.readFileSync(nativeCsvPath, 'utf8').trim().split('\n');
  if (lines.shift() !== 'time_ns,rc.v_out') throw new Error('unexpected native header');
  const native = new Map(lines.map((l) => l.split(',').map(Number)));
  let compared = 0, missing = 0, maxDiff = 0, overTolerance = 0, worst = null;
  for (const [t, v] of within) {
    if (!native.has(t)) { missing++; continue; }
    const diff = Math.abs(native.get(t) - v);
    compared++;
    if (diff > maxDiff) { maxDiff = diff; worst = { t, wasm: v, native: native.get(t) }; }
    if (diff > 1e-6) overTolerance++;
  }
  console.log(JSON.stringify({ native_samples: native.size, compared,
    missing_in_native: missing, max_abs_diff_v: maxDiff, worst,
    samples_over_1uV: overTolerance }, null, 2));
}
sim.free();
```
