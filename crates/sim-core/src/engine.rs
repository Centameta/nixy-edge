//! Deterministic simulation engine: load, step, inputs, probes, snapshots.
//!
//! Time is integer nanoseconds (`u64`). Transient solving uses fixed-step
//! backward Euler with a caller-selected integer step size; there is no
//! wall-clock access, randomness, filesystem access, or UI dependency in this
//! crate.

use std::collections::BTreeMap;

use circuit_core::{Netlist, ProbeKind};
use serde::{Deserialize, Serialize};

use crate::error::SimError;
use crate::pin::{DriveState, LogicLevel, PinDriver, PinReading, PinState};
use crate::solver::{CompiledCircuit, INITIAL_SOLVE_DT_S, ProbeTarget, SolveRequest, node_voltage};

/// Default fixed transient step in integer nanoseconds (1 µs).
pub const DEFAULT_STEP_NS: u64 = 1_000;

/// Snapshot schema version string.
pub const SNAPSHOT_SCHEMA_VERSION: &str = "1.0";

/// Engine crate version (`0.1.0`), mirroring the package manifest.
pub const SIM_CORE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// External input change applied at the current simulation time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input {
    /// Close or open a switch component by id.
    Switch {
        /// Switch component id.
        component: String,
        /// Desired closed state.
        closed: bool,
    },
    /// Set the drive state of an `mcu_gpio` component by id. `HiZ` releases
    /// the pad; `DriveHigh`/`DriveLow` drive it through the pin drive
    /// resistance.
    PinDrive {
        /// `mcu_gpio` component id.
        component: String,
        /// Desired drive state.
        state: DriveState,
    },
}

/// One probe reading at the current simulation time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProbeSample {
    /// Probe identifier from the netlist.
    pub probe: String,
    /// Probe kind (`net_voltage`, `gpio_level`, or `current`).
    pub kind: String,
    /// Reading in the probe's schema unit.
    pub value: f64,
    /// Schema unit (`V`, `logic`, or `A`).
    pub unit: String,
    /// Simulation time of the reading in integer nanoseconds.
    pub time_ns: u64,
}

/// DC operating point: node voltages and component currents with capacitors
/// open and the current switch/pin states applied.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OperatingPoint {
    /// Voltage of every net id in volts (ground nets are `0.0`).
    pub node_voltages: BTreeMap<String, f64>,
    /// Current through every component that reports a branch current, in
    /// amperes, positive from the component's first pin (`a`, `pos`,
    /// `anode`) to its second pin (`b`, `neg`, `cathode`).
    pub component_currents: BTreeMap<String, f64>,
}

/// Full simulation state for bit-exact branching and restore.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    /// Snapshot schema version (`1.0`).
    pub schema_version: String,
    /// Netlist id the snapshot was captured from.
    pub netlist_id: String,
    /// Simulation time in integer nanoseconds.
    pub time_ns: u64,
    /// Fixed transient step in integer nanoseconds.
    pub step_ns: u64,
    /// Last solved voltage of every net id in volts.
    pub node_voltages: BTreeMap<String, f64>,
    /// Last solved current of every branch-current component in amperes.
    pub component_currents: BTreeMap<String, f64>,
    /// Capacitor voltages (pin `a` minus pin `b`) in volts.
    pub capacitor_voltages: BTreeMap<String, f64>,
    /// Switch closed states by component id.
    pub switch_states: BTreeMap<String, bool>,
    /// MCU GPIO pad states by component id.
    pub pin_states: BTreeMap<String, PinState>,
}

impl Snapshot {
    /// Serializes the snapshot to deterministic pretty-printed JSON with a
    /// trailing newline. Maps use sorted keys, so identical state produces
    /// identical bytes.
    pub fn to_json(&self) -> Result<String, SimError> {
        let mut json =
            serde_json::to_string_pretty(self).map_err(|error| SimError::InvalidSnapshot {
                message: error.to_string(),
            })?;
        json.push('\n');
        Ok(json)
    }

    /// Parses a snapshot from JSON produced by [`Self::to_json`] or an
    /// equivalent object.
    pub fn from_json(json: &str) -> Result<Self, SimError> {
        serde_json::from_str(json).map_err(|error| SimError::InvalidSnapshot {
            message: error.to_string(),
        })
    }
}

/// Deterministic circuit simulation session.
#[derive(Debug, Clone)]
pub struct Engine {
    circuit: CompiledCircuit,
    step_ns: u64,
    time_ns: u64,
    capacitor_voltages: Vec<f64>,
    switch_states: Vec<bool>,
    pin_states: Vec<PinState>,
    node_voltages: Vec<f64>,
    component_currents: BTreeMap<String, f64>,
}

impl Engine {
    /// Loads a netlist with the default [`DEFAULT_STEP_NS`] transient step.
    ///
    /// The netlist is validated with `circuit-core` ERC; any error-severity
    /// diagnostic is returned as [`SimError::InvalidNetlist`]. The t = 0
    /// solution is computed immediately from initial capacitor voltages, so
    /// probes and `read_pin` are available before the first step.
    pub fn load(netlist: &Netlist) -> Result<Self, SimError> {
        Self::load_with_step(netlist, DEFAULT_STEP_NS)
    }

    /// Loads a netlist with an explicit fixed transient step in integer
    /// nanoseconds. `step_ns` must be greater than zero.
    pub fn load_with_step(netlist: &Netlist, step_ns: u64) -> Result<Self, SimError> {
        if step_ns == 0 {
            return Err(SimError::InvalidStepSize { step_ns });
        }
        let circuit = CompiledCircuit::compile(netlist)?;
        let capacitor_voltages = circuit
            .capacitors
            .iter()
            .map(|capacitor| capacitor.initial_voltage)
            .collect();
        let switch_states = circuit
            .switches
            .iter()
            .map(|switch| switch.closed)
            .collect();
        let pin_states = circuit
            .gpios
            .iter()
            .map(|gpio| PinState::new(gpio.logic_voltage))
            .collect();
        let mut engine = Self {
            circuit,
            step_ns,
            time_ns: 0,
            capacitor_voltages,
            switch_states,
            pin_states,
            node_voltages: Vec::new(),
            component_currents: BTreeMap::new(),
        };
        let initial = engine.circuit.solve(&SolveRequest {
            switch_states: &engine.switch_states,
            pin_states: &engine.pin_states,
            capacitor_voltages: Some(&engine.capacitor_voltages),
            dt_s: INITIAL_SOLVE_DT_S,
            time_ns: 0,
        })?;
        engine.node_voltages = initial.node_voltages;
        engine.component_currents = initial.component_currents;
        Ok(engine)
    }

    /// Parses Circuit Netlist 1.0 JSON and loads it with the default step.
    pub fn load_json(json: &str) -> Result<Self, SimError> {
        let netlist =
            Netlist::from_json_str(json).map_err(|error| SimError::Json(error.to_string()))?;
        Self::load(&netlist)
    }

    /// Netlist document id of the loaded circuit.
    pub fn netlist_id(&self) -> &str {
        &self.circuit.netlist_id
    }

    /// Fixed transient step in integer nanoseconds.
    pub fn step_ns(&self) -> u64 {
        self.step_ns
    }

    /// Current simulation time in integer nanoseconds.
    pub fn time_ns(&self) -> u64 {
        self.time_ns
    }

    /// Advances the simulation by exactly one fixed step and returns the new
    /// simulation time in nanoseconds.
    pub fn step(&mut self) -> Result<u64, SimError> {
        let next_time = self
            .time_ns
            .checked_add(self.step_ns)
            .ok_or(SimError::TimeOverflow)?;
        let dt_s = self.step_ns as f64 * 1e-9;
        let result = self.circuit.solve(&SolveRequest {
            switch_states: &self.switch_states,
            pin_states: &self.pin_states,
            capacitor_voltages: Some(&self.capacitor_voltages),
            dt_s,
            time_ns: next_time,
        })?;
        let mut next_capacitor_voltages = Vec::with_capacity(self.circuit.capacitors.len());
        for capacitor in &self.circuit.capacitors {
            let a = node_voltage(&result.node_voltages, capacitor.a);
            let b = node_voltage(&result.node_voltages, capacitor.b);
            next_capacitor_voltages.push(a - b);
        }
        self.capacitor_voltages = next_capacitor_voltages;
        self.node_voltages = result.node_voltages;
        self.component_currents = result.component_currents;
        self.time_ns = next_time;
        Ok(self.time_ns)
    }

    /// Advances the simulation by `duration_ns`, which must be an integer
    /// multiple of the engine step size. Returns the new simulation time.
    pub fn run(&mut self, duration_ns: u64) -> Result<u64, SimError> {
        if !duration_ns.is_multiple_of(self.step_ns) {
            return Err(SimError::InvalidDuration {
                duration_ns,
                step_ns: self.step_ns,
            });
        }
        let steps = duration_ns / self.step_ns;
        for _ in 0..steps {
            self.step()?;
        }
        Ok(self.time_ns)
    }

    /// Applies an external input change at the current simulation time. The
    /// change takes effect on the next `step`/`run`; readings before the next
    /// step still reflect the previous solve.
    pub fn set_input(&mut self, input: Input) -> Result<(), SimError> {
        match input {
            Input::Switch { component, closed } => {
                let index = self
                    .circuit
                    .switch_index
                    .get(&component)
                    .copied()
                    .ok_or(SimError::UnknownComponent { component })?;
                self.switch_states[index] = closed;
                Ok(())
            }
            Input::PinDrive { component, state } => {
                let index = self
                    .circuit
                    .gpio_index
                    .get(&component)
                    .copied()
                    .ok_or(SimError::UnknownComponent { component })?;
                self.pin_states[index].drive = state;
                Ok(())
            }
        }
    }

    /// Copies drive states and logic thresholds from a [`PinDriver`] onto
    /// every `mcu_gpio` component. All thresholds are validated before any
    /// state changes, so a rejected driver leaves the engine unchanged.
    pub fn apply_pin_driver(&mut self, driver: &dyn PinDriver) -> Result<(), SimError> {
        let mut updates = Vec::with_capacity(self.circuit.gpios.len());
        for gpio in &self.circuit.gpios {
            let drive = driver.drive_state(&gpio.id);
            let threshold = driver.logic_threshold_v(&gpio.id);
            if !threshold.is_finite() || threshold <= 0.0 {
                return Err(SimError::InvalidInput {
                    component: gpio.id.clone(),
                    message: format!(
                        "logic threshold must be a positive finite voltage (got {threshold})"
                    ),
                });
            }
            updates.push((drive, threshold));
        }
        for (index, (drive, threshold)) in updates.into_iter().enumerate() {
            self.pin_states[index].drive = drive;
            self.pin_states[index].threshold_v = threshold;
        }
        Ok(())
    }

    /// Sets the logic threshold in volts used when reading one `mcu_gpio`
    /// component back as a logic level.
    pub fn set_logic_threshold(
        &mut self,
        component: &str,
        threshold_v: f64,
    ) -> Result<(), SimError> {
        let index = self
            .circuit
            .gpio_index
            .get(component)
            .copied()
            .ok_or_else(|| SimError::UnknownComponent {
                component: component.to_owned(),
            })?;
        if !threshold_v.is_finite() || threshold_v <= 0.0 {
            return Err(SimError::InvalidInput {
                component: component.to_owned(),
                message: format!(
                    "logic threshold must be a positive finite voltage (got {threshold_v})"
                ),
            });
        }
        self.pin_states[index].threshold_v = threshold_v;
        Ok(())
    }

    /// Reads an `mcu_gpio` component back as a logic level by comparing its
    /// pad net voltage with the pad's logic threshold.
    pub fn read_pin(&self, component: &str) -> Result<PinReading, SimError> {
        let index = self
            .circuit
            .gpio_index
            .get(component)
            .copied()
            .ok_or_else(|| SimError::UnknownComponent {
                component: component.to_owned(),
            })?;
        let state = self.pin_states[index];
        let voltage_v = node_voltage(&self.node_voltages, self.circuit.gpios[index].pad);
        Ok(PinReading {
            logic: LogicLevel::from_voltage(voltage_v, state.threshold_v),
            voltage_v,
            threshold_v: state.threshold_v,
        })
    }

    /// Returns the current reading of a named probe from the last solve.
    pub fn probe(&self, probe_id: &str) -> Result<ProbeSample, SimError> {
        let probe = self
            .circuit
            .probe(probe_id)
            .ok_or_else(|| SimError::UnknownProbe {
                probe: probe_id.to_owned(),
            })?;
        let value = match &probe.target {
            ProbeTarget::Net(net) => node_voltage(&self.node_voltages, *net),
            ProbeTarget::Gpio(index) => {
                let state = self.pin_states[*index];
                let voltage = node_voltage(&self.node_voltages, self.circuit.gpios[*index].pad);
                if LogicLevel::from_voltage(voltage, state.threshold_v) == LogicLevel::High {
                    1.0
                } else {
                    0.0
                }
            }
            ProbeTarget::Current(component) => {
                *self.component_currents.get(component).ok_or_else(|| {
                    SimError::UnknownComponent {
                        component: component.clone(),
                    }
                })?
            }
        };
        let kind = match probe.kind {
            ProbeKind::NetVoltage => ProbeKind::NetVoltage.as_str(),
            ProbeKind::GpioLevel => ProbeKind::GpioLevel.as_str(),
            ProbeKind::Current => ProbeKind::Current.as_str(),
        };
        Ok(ProbeSample {
            probe: probe.id.clone(),
            kind: kind.to_owned(),
            value,
            unit: probe.unit.to_owned(),
            time_ns: self.time_ns,
        })
    }

    /// Solves the DC operating point with capacitors open and the current
    /// switch and pin states applied. Does not change the engine state.
    pub fn operating_point(&self) -> Result<OperatingPoint, SimError> {
        let result = self.circuit.solve(&SolveRequest {
            switch_states: &self.switch_states,
            pin_states: &self.pin_states,
            capacitor_voltages: None,
            dt_s: 0.0,
            time_ns: self.time_ns,
        })?;
        let mut node_voltages = BTreeMap::new();
        for (index, net_id) in self.circuit.node_ids.iter().enumerate() {
            node_voltages.insert(net_id.clone(), result.node_voltages[index]);
        }
        for net_id in &self.circuit.ground_ids {
            node_voltages.insert(net_id.clone(), 0.0);
        }
        Ok(OperatingPoint {
            node_voltages,
            component_currents: result.component_currents,
        })
    }

    /// Captures the complete engine state. Two engines at the same state
    /// produce byte-identical [`Snapshot::to_json`] output.
    pub fn snapshot(&self) -> Snapshot {
        let mut node_voltages = BTreeMap::new();
        for (index, net_id) in self.circuit.node_ids.iter().enumerate() {
            node_voltages.insert(net_id.clone(), self.node_voltages[index]);
        }
        for net_id in &self.circuit.ground_ids {
            node_voltages.insert(net_id.clone(), 0.0);
        }
        let capacitor_voltages = self
            .circuit
            .capacitors
            .iter()
            .zip(&self.capacitor_voltages)
            .map(|(capacitor, voltage)| (capacitor.id.clone(), *voltage))
            .collect();
        let switch_states = self
            .circuit
            .switches
            .iter()
            .zip(&self.switch_states)
            .map(|(switch, closed)| (switch.id.clone(), *closed))
            .collect();
        let pin_states = self
            .circuit
            .gpios
            .iter()
            .zip(&self.pin_states)
            .map(|(gpio, state)| (gpio.id.clone(), *state))
            .collect();
        Snapshot {
            schema_version: SNAPSHOT_SCHEMA_VERSION.to_owned(),
            netlist_id: self.circuit.netlist_id.clone(),
            time_ns: self.time_ns,
            step_ns: self.step_ns,
            node_voltages,
            component_currents: self.component_currents.clone(),
            capacitor_voltages,
            switch_states,
            pin_states,
        }
    }

    /// Replaces engine state with a snapshot captured from a session with the
    /// same netlist and step size.
    pub fn restore(&mut self, snapshot: &Snapshot) -> Result<(), SimError> {
        if snapshot.schema_version != SNAPSHOT_SCHEMA_VERSION {
            return Err(SimError::InvalidSnapshot {
                message: format!(
                    "unsupported snapshot schema version {:?}",
                    snapshot.schema_version
                ),
            });
        }
        if snapshot.netlist_id != self.circuit.netlist_id {
            return Err(SimError::InvalidSnapshot {
                message: format!(
                    "snapshot netlist {:?} does not match loaded netlist {:?}",
                    snapshot.netlist_id, self.circuit.netlist_id
                ),
            });
        }
        if snapshot.step_ns != self.step_ns {
            return Err(SimError::InvalidSnapshot {
                message: format!(
                    "snapshot step_ns {} does not match engine step_ns {}",
                    snapshot.step_ns, self.step_ns
                ),
            });
        }

        let net_ids = self.circuit.net_ids();
        let capacitor_ids: Vec<String> = self
            .circuit
            .capacitors
            .iter()
            .map(|capacitor| capacitor.id.clone())
            .collect();
        let switch_ids: Vec<String> = self
            .circuit
            .switches
            .iter()
            .map(|switch| switch.id.clone())
            .collect();
        let gpio_ids: Vec<String> = self
            .circuit
            .gpios
            .iter()
            .map(|gpio| gpio.id.clone())
            .collect();
        let current_ids = self.circuit.current_component_ids();
        check_exact_keys(&snapshot.node_voltages, &net_ids, "node_voltages")?;
        check_exact_keys(
            &snapshot.component_currents,
            &current_ids,
            "component_currents",
        )?;
        check_exact_keys(
            &snapshot.capacitor_voltages,
            &capacitor_ids,
            "capacitor_voltages",
        )?;
        check_exact_keys(&snapshot.switch_states, &switch_ids, "switch_states")?;
        check_exact_keys(&snapshot.pin_states, &gpio_ids, "pin_states")?;

        for (net_id, voltage) in &snapshot.node_voltages {
            if !voltage.is_finite() {
                return Err(SimError::InvalidSnapshot {
                    message: format!("node voltage for `{net_id}` is not finite"),
                });
            }
            if self.circuit.ground_ids.contains(net_id) && *voltage != 0.0 {
                return Err(SimError::InvalidSnapshot {
                    message: format!("ground net `{net_id}` must be 0.0 V in a snapshot"),
                });
            }
        }
        for (component, current) in &snapshot.component_currents {
            if !current.is_finite() {
                return Err(SimError::InvalidSnapshot {
                    message: format!("component current for `{component}` is not finite"),
                });
            }
        }
        for (capacitor, voltage) in &snapshot.capacitor_voltages {
            if !voltage.is_finite() {
                return Err(SimError::InvalidSnapshot {
                    message: format!("capacitor voltage for `{capacitor}` is not finite"),
                });
            }
        }
        for (component, state) in &snapshot.pin_states {
            if !state.logic_voltage_v.is_finite() || state.logic_voltage_v <= 0.0 {
                return Err(SimError::InvalidSnapshot {
                    message: format!("pin `{component}` logic voltage must be positive and finite"),
                });
            }
            if !state.threshold_v.is_finite() || state.threshold_v <= 0.0 {
                return Err(SimError::InvalidSnapshot {
                    message: format!("pin `{component}` threshold must be positive and finite"),
                });
            }
        }

        let next_capacitor_voltages = self
            .circuit
            .capacitors
            .iter()
            .map(|capacitor| snapshot.capacitor_voltages[&capacitor.id])
            .collect();
        let next_switch_states = self
            .circuit
            .switches
            .iter()
            .map(|switch| snapshot.switch_states[&switch.id])
            .collect();
        let next_pin_states = self
            .circuit
            .gpios
            .iter()
            .map(|gpio| snapshot.pin_states[&gpio.id])
            .collect();
        let next_node_voltages = self
            .circuit
            .node_ids
            .iter()
            .map(|net_id| snapshot.node_voltages[net_id])
            .collect();

        self.time_ns = snapshot.time_ns;
        self.capacitor_voltages = next_capacitor_voltages;
        self.switch_states = next_switch_states;
        self.pin_states = next_pin_states;
        self.node_voltages = next_node_voltages;
        self.component_currents = snapshot.component_currents.clone();
        Ok(())
    }
}

fn check_exact_keys<T>(
    map: &BTreeMap<String, T>,
    expected: &[String],
    what: &str,
) -> Result<(), SimError> {
    let matches = map.len() == expected.len() && expected.iter().all(|key| map.contains_key(key));
    if matches {
        Ok(())
    } else {
        Err(SimError::InvalidSnapshot {
            message: format!("{what} keys do not match the loaded netlist"),
        })
    }
}
