//! Deterministic, headless mixed-signal simulation core.
//!
//! `sim-core` adds a modified nodal analysis (MNA) DC operating-point solver,
//! a fixed-timestep backward-Euler transient solver, and a narrow digital pin
//! driver boundary on top of the [`circuit_core`] Circuit Netlist 1.0 schema.
//!
//! Simulation time is always integer nanoseconds (`u64`). The crate has no
//! wall-clock, randomness, OS, filesystem, thread, or UI dependencies, so a
//! native CLI/CI run and a WASM build execute the same arithmetic in the same
//! order and produce identical results.
//!
//! # Modeling limits
//!
//! This crate is an educational/engineering model, not a hardware-validated
//! simulator. It does **not** model real pad geometry, noise, human body
//! grounding paths, temperature, parasitic inductance or capacitance,
//! semiconductor physics beyond a piecewise-linear diode, or analog
//! peripherals (ADC, timers, comparators). Pin drive states use an ideal
//! source behind a fixed series resistance, power-net nominal voltages are
//! metadata only (supplies must be modeled as voltage sources or driven
//! pins), and results are **not** claimed to match physical hardware. See
//! `crates/sim-core/README.md` for the full list and the step-size versus
//! accuracy trade-off.
//!
//! # Example
//!
//! ```
//! use circuit_core::Netlist;
//! use sim_core::{Engine, LogicLevel, Snapshot};
//!
//! let json = r#"{
//!   "schema_version": "1.0",
//!   "id": "rc-demo",
//!   "components": [
//!     {"id": "V1", "kind": "voltage_source", "voltage": {"value": 3.3, "unit": "V"},
//!      "pins": {"pos": "in", "neg": "gnd"}},
//!     {"id": "R1", "kind": "resistor", "resistance": {"value": 10000, "unit": "ohm"},
//!      "pins": {"a": "in", "b": "out"}},
//!     {"id": "C1", "kind": "capacitor", "capacitance": {"value": 1e-7, "unit": "F"},
//!      "pins": {"a": "out", "b": "gnd"}},
//!     {"id": "GPIO_PA0", "kind": "mcu_gpio", "mcu": "mcu1", "pin": "PA0",
//!      "direction": "analog_input", "pins": {"pad": "out"}}
//!   ],
//!   "mcu": {"id": "mcu1", "chip": "stm32f401", "core_clock_hz": 84000000},
//!   "nets": [
//!     {"id": "gnd", "kind": "ground"},
//!     {"id": "in", "kind": "signal"},
//!     {"id": "out", "kind": "signal"}
//!   ],
//!   "probes": [
//!     {"id": "v_out", "kind": "net_voltage", "net": "out", "unit": "V"},
//!     {"id": "pa0_level", "kind": "gpio_level", "component": "GPIO_PA0", "unit": "logic"}
//!   ]
//! }"#;
//!
//! let netlist = Netlist::from_json_str(json).expect("valid netlist");
//! let mut engine = Engine::load_with_step(&netlist, 10_000).expect("engine");
//! assert_eq!(engine.read_pin("GPIO_PA0").expect("pin").logic, LogicLevel::Low);
//! engine.run(1_000_000).expect("1 ms");
//! let v_out = engine.probe("v_out").expect("probe").value;
//! assert!(v_out > 2.0 && v_out < 3.3);
//! assert_eq!(engine.read_pin("GPIO_PA0").expect("pin").logic, LogicLevel::High);
//! let snapshot = engine.snapshot();
//! let restored = Snapshot::from_json(&snapshot.to_json().expect("json")).expect("parse");
//! assert_eq!(snapshot, restored);
//! ```

mod engine;
mod error;
mod linalg;
mod pin;
mod solver;

pub use engine::{
    DEFAULT_STEP_NS, Engine, Input, OperatingPoint, ProbeSample, SIM_CORE_VERSION,
    SNAPSHOT_SCHEMA_VERSION, Snapshot,
};
pub use error::SimError;
pub use pin::{
    DEFAULT_LOGIC_THRESHOLD_V, DEFAULT_LOGIC_VOLTAGE_V, DriveState, LogicLevel, PinBank, PinDriver,
    PinReading, PinState,
};
