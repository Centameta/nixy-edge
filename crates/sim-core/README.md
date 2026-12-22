# sim-core

Deterministic, headless simulation core for the Nixy Edge circuit playground.
`sim-core` `0.1.0` depends on [`circuit-core`](../circuit-core) for the Circuit
Netlist 1.0 schema and adds:

- a modified nodal analysis (MNA) **DC operating-point** solver,
- a fixed-timestep **backward-Euler transient** solver for RC networks, and
- a narrow **digital pin driver** boundary (`HiZ`, `DriveHigh`, `DriveLow`,
  logic-threshold readback, switch and pin input toggles).

All simulation time is integer nanoseconds (`u64`). The crate has no
wall-clock, randomness, OS, filesystem, thread, or UI dependencies, so native
CLI/CI runs and WASM builds execute the same arithmetic in the same order and
produce identical results.

## Engine API

```rust
use circuit_core::Netlist;
use sim_core::{DriveState, Engine, Input, PinBank, PinDriver, Snapshot};

let netlist = Netlist::from_json_str(json)?;
let mut engine = Engine::load_with_step(&netlist, 1_000)?; // 1 us fixed step
engine.set_input(Input::PinDrive { component: "GPIO_SEND".into(), state: DriveState::DriveHigh })?;
engine.set_input(Input::Switch { component: "SW_FINGER".into(), closed: true })?;
engine.run(120_000)?;                                      // integer nanoseconds
let level = engine.read_pin("GPIO_RECV")?;                 // logic + voltage + threshold
let v = engine.probe("v_receive")?;                        // {probe, kind, value, unit, time_ns}
let saved = engine.snapshot();
let json = saved.to_json()?;                               // deterministic JSON
engine.restore(&Snapshot::from_json(&json)?)?;
```

| Operation | Method | Notes |
| --- | --- | --- |
| `load` | `Engine::load(&Netlist)`, `Engine::load_with_step(&Netlist, step_ns)`, `Engine::load_json(&str)` | Validates with `circuit-core` ERC; error-severity diagnostics become `SimError::InvalidNetlist`. Computes the t = 0 solution from initial capacitor voltages. |
| `step` / `run` | `Engine::step()`, `Engine::run(duration_ns)` | Fixed step `step_ns`; `run` requires `duration_ns` to be a multiple of `step_ns`. Time overflow is a structured error. |
| `set_input` | `Engine::set_input(Input::Switch { .. } \| Input::PinDrive { .. })` | Applied at the current time; takes effect on the next step. Does not advance time. |
| `read_pin` | `Engine::read_pin(component)` | Returns `PinReading { logic, voltage_v, threshold_v }`. |
| `probe` | `Engine::probe(probe_id)` | Returns the last solved `net_voltage` (`V`), `gpio_level` (`logic`, 1.0/0.0), or `current` (`A`) reading. |
| `snapshot` / `restore` | `Engine::snapshot()`, `Engine::restore(&Snapshot)`, `Snapshot::to_json()`, `Snapshot::from_json(&str)` | Captures time, capacitor voltages, switch states, pin states, node voltages, and branch currents. Restore is bit-exact for the same netlist and step size. |
| DC operating point | `Engine::operating_point()` | Capacitors open; current switch/pin states applied; does not mutate engine state. |

### Pin driver boundary

`PinDriver` is the decoupling point for a CPU emulator or scripted front end:

```rust
pub trait PinDriver {
    fn drive_state(&self, component: &str) -> DriveState;   // HiZ | DriveHigh | DriveLow
    fn logic_threshold_v(&self, _component: &str) -> f64 { 1.65 }
}
```

`component` is an `mcu_gpio` component id (`GPIO_PA5`). `Engine::apply_pin_driver`
copies drive states and logic thresholds onto every pad after validating all
thresholds (a rejected driver leaves the engine unchanged). `PinBank` is a
small in-memory implementation for tests and scripted inputs. `DriveHigh` and
`DriveLow` drive the pad net through a fixed `1 ohm` series resistance;
`HiZ` releases the pad. Logic readback is `voltage_v > threshold_v`; the
default threshold is half the pad's `logic_voltage` (3.3 V when omitted).

## Solver model

The compiled circuit is indexed in canonical id order and solved as a dense
MNA system with Gaussian elimination and partial pivoting. One solve stamps:

| Element | Model |
| --- | --- |
| Resistor | Linear conductance `1 / R`. |
| Capacitor | **DC**: open circuit. **Transient**: backward-Euler companion conductance `C / dt` plus a current source `C / dt * Vc_prev`. Initial voltage comes from `initial_voltage` (default 0 V, pin `a` positive relative to pin `b`). |
| Voltage source | Ideal source with a branch-current unknown; `pos - neg = voltage`. Branch current probe sign is passive (`pos` to `neg` through the element), so a source delivering power reports a negative current. |
| Switch | Linear resistance: `on_resistance` (default `0.01 ohm`, zero clamped to `1e-9 ohm`) when closed, `off_resistance` (default `1e12 ohm`) when open. Toggled with `Input::Switch`. |
| Diode | Piecewise linear: off (no current) while `V_anode - V_cathode <= Vf`; conducting as `Vf` (default `0.7 V`) plus `1 ohm` series resistance when forward biased. Solved by deterministic on/off iteration (max 64 passes, `SimError::NonConvergent` if it does not settle). |
| `mcu_gpio` | Norton drive: `1 ohm` from the pad net to `logic_voltage` (`DriveHigh`), ground (`DriveLow`), or nothing (`HiZ`). |
| Every node | `GMIN = 1e-12 S` to ground so floating nodes (open switch branches, open capacitors at DC, isolated pads) remain solvable. |

Other constants: the t = 0 solution uses a `1 ps` capacitor companion step to
turn initial capacitor voltages into node voltages without creating ideal
voltage-source loops between parallel capacitors. The default transient step is
`DEFAULT_STEP_NS = 1_000` (1 µs). `Power` nets are ordinary nodes: their
nominal `voltage` is metadata checked by ERC and is **not** implicitly stamped
as a supply; model supplies as `voltage_source` components or driven pads.

### Time base and determinism

- Time is `u64` nanoseconds; `step` adds `step_ns` with an overflow check.
- All iteration order comes from sorted ids (canonicalized netlist), never
  from hash-map iteration order.
- The solver uses only IEEE-754 `+`, `-`, `*`, `/` in a fixed order; no
  transcendental functions, randomness, or wall-clock calls.
- Snapshot JSON uses sorted maps and serde_json with the `float_roundtrip`
  feature so f64 values round-trip bit-exactly.

## Step size vs. accuracy

Backward Euler is first order: for `x = dt / tau`, one step multiplies the
capacitor's remaining voltage by `1 / (1 + x)`, so the simulated decay is
`(1 + x)^-n` instead of `exp(-n * x)`. The worst-case charge error over
`0..5 tau` as a fraction of `Vs` (R = 10 kohm, C = 100 nF, tau = 1 ms):

| Step `dt` | `dt / tau` | Worst-case error / `Vs` |
| --- | --- | --- |
| 100 µs | 1 / 10 | 1.766 % |
| 40 µs | 1 / 25 | 0.724 % |
| 20 µs | 1 / 50 | 0.365 % |
| 10 µs | 1 / 100 | 0.183 % |
| 5 µs | 1 / 200 | 0.092 % |
| 2.5 µs | 1 / 400 | 0.046 % |

The test suite pins `dt = tau / 200` to a `0.2 %` of `Vs` tolerance (the
measured worst case is `0.092 %`), asserts the error decreases monotonically
as the step shrinks, and checks first-order convergence. For the capacitive
touch fixture (1 Mohm, 20 pF open / 120 pF with finger), a 1 µs step gives a
threshold crossing of about 15 µs open versus 84 µs with the 100 pF finger
branch closed, against analytic `tau * ln(2)` values of 13.9 µs and 83.2 µs.

## Snapshot format

```json
{
  "schema_version": "1.0",
  "netlist_id": "rc-oscilloscope-lab",
  "time_ns": 400000,
  "step_ns": 10000,
  "node_voltages": { "gnd": 0.0, "in": 3.299778367846544, "out": 1.0834568662878028 },
  "component_currents": { "C1": 0.0002216321490724193, "R1": 0.0002216321501558741 },
  "capacitor_voltages": { "C1": 1.0834568662878028 },
  "switch_states": {},
  "pin_states": {
    "GPIO_PA0": { "drive": "hiz", "logic_voltage_v": 3.3, "threshold_v": 1.65 },
    "GPIO_PA5": { "drive": "drive_high", "logic_voltage_v": 3.3, "threshold_v": 1.65 }
  }
}
```

`restore` rejects snapshots with a different schema version, netlist id, step
size, missing/extra keys, non-finite numbers, or non-zero ground voltages, and
leaves the engine unchanged on error.

## Modeling limits

This crate is an engineering/teaching model. It is **not** validated against
physical hardware and makes **no claim** of matching a real board.

- **No real pad geometry.** The capacitive touch fixture is a lumped 20 pF pad
  and a switchable 100 pF finger branch. Trace capacitance, pad area, overlay
  thickness, fringe fields, and PCB stackup are not modeled.
- **No noise.** There is no thermal, shot, 1/f, supply, or quantization noise,
  and no random sampling jitter.
- **No human grounding path.** A finger is only a 100 pF capacitor to ground;
  body resistance, mains pickup, and grounding through a person or chassis are
  not modeled.
- **No unmodeled analog peripherals.** ADC sampling/hold, comparators,
  timers, PWM, op-amps, references, temperature, and ESD structures are absent.
- **No inductance, current sources, transmission lines, or transformers.**
- **Idealized devices.** Voltage sources are ideal; pin drives are an ideal
  source behind 1 ohm; switches are linear two-value resistors; diodes are
  piecewise linear (`Vf` + 1 ohm); there is no semiconductor physics,
  reverse breakdown, or junction capacitance.
- **`GMIN` loading.** The `1e-12 S` node-to-ground conductance slightly loads
  high-impedance nodes (sub-microvolt here) and keeps floating nodes solvable.
- **Fixed step only.** No adaptive timestep, no trap/gear integration, no
  event-driven exact switching times; a threshold crossing is resolved to the
  next fixed step.
- **Power nets are metadata.** Their nominal voltage is not implicitly
  applied; supplies must be modeled as `voltage_source` components or driven
  pads.
- **No physical validation.** The tests compare against analytic RC formulas,
  a lumped capacitance ratio, and golden files — not bench measurements.

## Errors

Every fallible operation returns `SimError`: `Json`, `InvalidNetlist { diagnostics }`,
`NoGround`, `UnknownNet`, `UnknownComponent`, `UnknownProbe`, `InvalidInput`,
`InvalidStepSize`, `InvalidDuration`, `TimeOverflow`, `Singular { time_ns, column }`,
`NonConvergent`, `NonFinite`, and `InvalidSnapshot`. No operation panics on
malformed or singular input; a singular MNA system (for example two identical
ideal voltage sources in parallel) returns `SimError::Singular`.

## Tests

```sh
cargo fmt --all --check
cargo clippy -p sim-core --all-targets -- -D warnings
cargo test -p sim-core
cargo check -p sim-core --target wasm32-unknown-unknown
```

- `tests/rc_analytic.rs` — charge/discharge against `Vs * (1 - exp(-t / (R*C)))`
  and `V0 * exp(-t / (R*C))`, plus the step-size error table above.
- `tests/capacitive_touch.rs` — open 20 pF pad vs. closed 100 pF finger branch
  using the shared `circuit-core` `capacitive-touch-lab.json` fixture.
- `tests/snapshot_restore.rs` — bit-for-bit snapshot/restore equivalence,
  JSON round-trip, and rejected-snapshot cases.
- `tests/golden.rs` — repeated runs byte-identical and matching
  `tests/fixtures/rc-charge-golden.json`.
- `tests/dc_and_errors.rs` — DC operating point (divider, open capacitor),
  diode/switch models, `PinDriver`/`PinBank` thresholds, and structured error
  paths.
