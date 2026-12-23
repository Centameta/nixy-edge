//! Versioned declarative circuit netlist schema, canonical deterministic JSON
//! serialization, and electrical rules checks (ERC).
//!
//! This crate owns the Circuit Netlist 1.0 JSON contract only: the schema,
//! canonical JSON serialization, and electrical rules checks (ERC). It is a
//! JSON projection of the LabWired board text (chip YAML plus system manifest
//! YAML), which stays the source of truth for simulation; the crate holds no
//! solver, no board-text parser, and no WASM facade. It is pure Rust with no
//! OS, filesystem, wall-clock, or UI dependencies; its only dependencies are
//! `serde` and `serde_json`.
//!
//! The schema is `Circuit Netlist 1.0` as defined in
//! `docs/PLAYGROUND_ARCHITECTURE.md` §7.3 of the `centameta.com` playground
//! blueprint, narrowed by `docs/decisions.md` §9.
//!
//! ```
//! use circuit_core::{Netlist, Severity};
//!
//! let json = include_str!("../tests/fixtures/rc-oscilloscope-lab.json");
//! let netlist = Netlist::from_json_str(json).expect("valid fixture");
//! assert!(netlist.validate().is_empty());
//! assert!(netlist.erc().iter().all(|d| d.severity != Severity::Error));
//! assert_eq!(netlist.to_canonical_json().expect("canonical"), json);
//! ```

mod canonical;
mod erc;
mod id;
mod quantity;
mod schema;

pub use canonical::CanonicalError;
pub use erc::{Diagnostic, DiagnosticCode, Severity};
pub use id::{ElementId, InvalidId, NetlistId};
pub use quantity::{Capacitance, Resistance, Voltage};
pub use schema::{
    Capacitor, Component, ComponentKind, Diode, DiodePins, GpioDirection, GpioPins, LayoutPosition,
    Mcu, McuGpio, Net, NetKind, Netlist, Probe, ProbeKind, Resistor, SchemaVersion, Switch,
    TwoTerminalPins, VoltageSource, VoltageSourcePins,
};
