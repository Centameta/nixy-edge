//! Netlist compilation and modified nodal analysis (MNA) solving.
//!
//! The compiler turns a validated [`circuit_core::Netlist`] into dense,
//! index-addressed element tables in canonical id order. The solver stamps
//! resistors, switches, independent voltage sources, pin drives, capacitors
//! (backward-Euler companion model in transient mode), and piecewise-linear
//! diodes into a dense MNA system and solves it with
//! [`crate::linalg::solve_dense`].

use std::collections::{BTreeMap, BTreeSet};

use circuit_core::{
    Component, Diagnostic, ElementId, NetKind, Netlist, Probe, ProbeKind, Severity,
};

use crate::error::SimError;
use crate::linalg::{LinearError, solve_dense};
use crate::pin::{DEFAULT_LOGIC_VOLTAGE_V, DriveState, PinState};

/// Tiny conductance added from every node to ground so floating nodes (for
/// example an open switch branch or a capacitor that is open at DC) remain
/// solvable.
pub(crate) const GMIN_S: f64 = 1e-12;

/// Series resistance used for `DriveHigh` / `DriveLow` pin drive states.
pub(crate) const PIN_DRIVE_RESISTANCE_OHM: f64 = 1.0;

/// Time step used only to establish the t = 0 node voltages from initial
/// capacitor voltages. Small enough that capacitors behave as fixed voltage
/// sources, without creating ideal-source loops between parallel capacitors.
pub(crate) const INITIAL_SOLVE_DT_S: f64 = 1e-12;

/// Default closed-state switch resistance in ohms.
const DEFAULT_ON_RESISTANCE_OHM: f64 = 0.01;

/// Minimum closed-state switch resistance in ohms (schema allows zero).
const MIN_ON_RESISTANCE_OHM: f64 = 1e-9;

/// Default open-state switch resistance in ohms.
const DEFAULT_OFF_RESISTANCE_OHM: f64 = 1e12;

/// Default diode forward voltage in volts.
const DEFAULT_DIODE_FORWARD_VOLTAGE_V: f64 = 0.7;

/// Series resistance of a conducting diode in ohms.
const DIODE_ON_RESISTANCE_OHM: f64 = 1.0;

/// Maximum piecewise-linear diode state iterations per solve.
const MAX_DIODE_ITERATIONS: usize = 64;

/// A compiled two-terminal element with resolved node indices.
#[derive(Debug, Clone)]
pub(crate) struct ResistorElem {
    pub(crate) id: String,
    pub(crate) a: Option<usize>,
    pub(crate) b: Option<usize>,
    pub(crate) resistance: f64,
}

/// A compiled capacitor with its initial voltage.
#[derive(Debug, Clone)]
pub(crate) struct CapacitorElem {
    pub(crate) id: String,
    pub(crate) a: Option<usize>,
    pub(crate) b: Option<usize>,
    pub(crate) capacitance: f64,
    pub(crate) initial_voltage: f64,
}

/// A compiled independent ideal voltage source.
#[derive(Debug, Clone)]
pub(crate) struct SourceElem {
    pub(crate) id: String,
    pub(crate) pos: Option<usize>,
    pub(crate) neg: Option<usize>,
    pub(crate) voltage: f64,
}

/// A compiled switch with effective on/off resistances.
#[derive(Debug, Clone)]
pub(crate) struct SwitchElem {
    pub(crate) id: String,
    pub(crate) a: Option<usize>,
    pub(crate) b: Option<usize>,
    pub(crate) closed: bool,
    pub(crate) on_resistance: f64,
    pub(crate) off_resistance: f64,
}

/// A compiled piecewise-linear diode.
#[derive(Debug, Clone)]
pub(crate) struct DiodeElem {
    pub(crate) id: String,
    pub(crate) anode: Option<usize>,
    pub(crate) cathode: Option<usize>,
    pub(crate) forward_voltage: f64,
}

/// A compiled `mcu_gpio` pad binding.
#[derive(Debug, Clone)]
pub(crate) struct GpioElem {
    pub(crate) id: String,
    pub(crate) pad: Option<usize>,
    pub(crate) logic_voltage: f64,
}

/// Resolved probe target.
#[derive(Debug, Clone)]
pub(crate) enum ProbeTarget {
    /// Net voltage; `None` is a ground net.
    Net(Option<usize>),
    /// Logic level of an `mcu_gpio` component (index into `gpios`).
    Gpio(usize),
    /// Current through a two-terminal component or voltage source (id).
    Current(String),
}

/// A compiled probe with resolved target.
#[derive(Debug, Clone)]
pub(crate) struct CompiledProbe {
    pub(crate) id: String,
    pub(crate) kind: ProbeKind,
    pub(crate) unit: &'static str,
    pub(crate) target: ProbeTarget,
}

/// A validated netlist compiled into index-addressed solver tables.
#[derive(Debug, Clone)]
pub(crate) struct CompiledCircuit {
    pub(crate) netlist_id: String,
    pub(crate) node_ids: Vec<String>,
    pub(crate) ground_ids: Vec<String>,
    pub(crate) resistors: Vec<ResistorElem>,
    pub(crate) capacitors: Vec<CapacitorElem>,
    pub(crate) sources: Vec<SourceElem>,
    pub(crate) switches: Vec<SwitchElem>,
    pub(crate) diodes: Vec<DiodeElem>,
    pub(crate) gpios: Vec<GpioElem>,
    pub(crate) probes: Vec<CompiledProbe>,
    pub(crate) gpio_index: BTreeMap<String, usize>,
    pub(crate) switch_index: BTreeMap<String, usize>,
    pub(crate) probe_index: BTreeMap<String, usize>,
}

/// Inputs to one MNA solve.
pub(crate) struct SolveRequest<'a> {
    pub(crate) switch_states: &'a [bool],
    pub(crate) pin_states: &'a [PinState],
    /// `Some` enables backward-Euler capacitor companion models with
    /// `dt_s`; `None` is a DC solve with capacitors open.
    pub(crate) capacitor_voltages: Option<&'a [f64]>,
    pub(crate) dt_s: f64,
    pub(crate) time_ns: u64,
}

/// Outputs of one MNA solve.
pub(crate) struct SolveResult {
    pub(crate) node_voltages: Vec<f64>,
    pub(crate) component_currents: BTreeMap<String, f64>,
}

fn resolve_node(
    node_of_net: &BTreeMap<String, Option<usize>>,
    id: &ElementId,
) -> Result<Option<usize>, SimError> {
    node_of_net
        .get(id.as_str())
        .copied()
        .ok_or_else(|| SimError::UnknownNet {
            net: id.as_str().to_owned(),
        })
}

impl CompiledCircuit {
    /// Validates and compiles a netlist into solver tables.
    pub(crate) fn compile(netlist: &Netlist) -> Result<Self, SimError> {
        let netlist = netlist.canonicalized();
        let diagnostics: Vec<Diagnostic> = netlist
            .erc()
            .into_iter()
            .filter(|diagnostic| diagnostic.severity == Severity::Error)
            .collect();
        if !diagnostics.is_empty() {
            return Err(SimError::InvalidNetlist { diagnostics });
        }

        let mut node_of_net: BTreeMap<String, Option<usize>> = BTreeMap::new();
        let mut node_ids: Vec<String> = Vec::new();
        let mut ground_ids: Vec<String> = Vec::new();
        for net in &netlist.nets {
            let id = net.id.as_str().to_owned();
            if net.kind == NetKind::Ground {
                ground_ids.push(id.clone());
                node_of_net.insert(id, None);
            } else {
                let index = node_ids.len();
                node_ids.push(id.clone());
                node_of_net.insert(id, Some(index));
            }
        }
        if ground_ids.is_empty() {
            return Err(SimError::NoGround);
        }

        let mut resistors = Vec::new();
        let mut capacitors = Vec::new();
        let mut sources = Vec::new();
        let mut switches = Vec::new();
        let mut diodes = Vec::new();
        let mut gpios = Vec::new();
        let mut gpio_index = BTreeMap::new();
        let mut switch_index = BTreeMap::new();

        for component in &netlist.components {
            match component {
                Component::Resistor(resistor) => resistors.push(ResistorElem {
                    id: resistor.id.as_str().to_owned(),
                    a: resolve_node(&node_of_net, &resistor.pins.a)?,
                    b: resolve_node(&node_of_net, &resistor.pins.b)?,
                    resistance: resistor.resistance.value,
                }),
                Component::Capacitor(capacitor) => capacitors.push(CapacitorElem {
                    id: capacitor.id.as_str().to_owned(),
                    a: resolve_node(&node_of_net, &capacitor.pins.a)?,
                    b: resolve_node(&node_of_net, &capacitor.pins.b)?,
                    capacitance: capacitor.capacitance.value,
                    initial_voltage: capacitor.initial_voltage.map_or(0.0, |v| v.value),
                }),
                Component::VoltageSource(source) => sources.push(SourceElem {
                    id: source.id.as_str().to_owned(),
                    pos: resolve_node(&node_of_net, &source.pins.pos)?,
                    neg: resolve_node(&node_of_net, &source.pins.neg)?,
                    voltage: source.voltage.value,
                }),
                Component::Switch(switch) => {
                    let raw_on = switch
                        .on_resistance
                        .map_or(DEFAULT_ON_RESISTANCE_OHM, |r| r.value);
                    let on_resistance = if raw_on <= 0.0 {
                        MIN_ON_RESISTANCE_OHM
                    } else {
                        raw_on
                    };
                    let off_resistance = switch
                        .off_resistance
                        .map_or(DEFAULT_OFF_RESISTANCE_OHM, |r| r.value);
                    let id = switch.id.as_str().to_owned();
                    switch_index.insert(id.clone(), switches.len());
                    switches.push(SwitchElem {
                        id,
                        a: resolve_node(&node_of_net, &switch.pins.a)?,
                        b: resolve_node(&node_of_net, &switch.pins.b)?,
                        closed: switch.closed,
                        on_resistance,
                        off_resistance,
                    });
                }
                Component::Diode(diode) => diodes.push(DiodeElem {
                    id: diode.id.as_str().to_owned(),
                    anode: resolve_node(&node_of_net, &diode.pins.anode)?,
                    cathode: resolve_node(&node_of_net, &diode.pins.cathode)?,
                    forward_voltage: diode
                        .forward_voltage
                        .map_or(DEFAULT_DIODE_FORWARD_VOLTAGE_V, |v| v.value),
                }),
                Component::McuGpio(gpio) => {
                    let id = gpio.id.as_str().to_owned();
                    gpio_index.insert(id.clone(), gpios.len());
                    gpios.push(GpioElem {
                        id,
                        pad: resolve_node(&node_of_net, &gpio.pins.pad)?,
                        logic_voltage: gpio
                            .logic_voltage
                            .map_or(DEFAULT_LOGIC_VOLTAGE_V, |v| v.value),
                    });
                }
            }
        }

        let mut probes = Vec::new();
        let mut probe_index = BTreeMap::new();
        for probe in &netlist.probes {
            let id = probe.id().as_str().to_owned();
            let compiled = match probe {
                Probe::NetVoltage { id: _, net } => CompiledProbe {
                    id: id.clone(),
                    kind: ProbeKind::NetVoltage,
                    unit: "V",
                    target: ProbeTarget::Net(resolve_node(&node_of_net, net)?),
                },
                Probe::GpioLevel { id: _, component } => {
                    let index = gpio_index.get(component.as_str()).copied().ok_or_else(|| {
                        SimError::UnknownComponent {
                            component: component.as_str().to_owned(),
                        }
                    })?;
                    CompiledProbe {
                        id: id.clone(),
                        kind: ProbeKind::GpioLevel,
                        unit: "logic",
                        target: ProbeTarget::Gpio(index),
                    }
                }
                Probe::Current { id: _, component } => {
                    let known = resistors.iter().any(|r| r.id == component.as_str())
                        || capacitors.iter().any(|c| c.id == component.as_str())
                        || sources.iter().any(|s| s.id == component.as_str())
                        || switches.iter().any(|s| s.id == component.as_str())
                        || diodes.iter().any(|d| d.id == component.as_str());
                    if !known {
                        return Err(SimError::UnknownComponent {
                            component: component.as_str().to_owned(),
                        });
                    }
                    CompiledProbe {
                        id: id.clone(),
                        kind: ProbeKind::Current,
                        unit: "A",
                        target: ProbeTarget::Current(component.as_str().to_owned()),
                    }
                }
            };
            probe_index.insert(id, probes.len());
            probes.push(compiled);
        }

        Ok(Self {
            netlist_id: netlist.id.as_str().to_owned(),
            node_ids,
            ground_ids,
            resistors,
            capacitors,
            sources,
            switches,
            diodes,
            gpios,
            probes,
            gpio_index,
            switch_index,
            probe_index,
        })
    }

    /// Returns the compiled probe with the given id.
    pub(crate) fn probe(&self, probe_id: &str) -> Option<&CompiledProbe> {
        self.probe_index
            .get(probe_id)
            .and_then(|index| self.probes.get(*index))
    }

    /// Returns every net id (nodes plus ground nets), sorted.
    pub(crate) fn net_ids(&self) -> Vec<String> {
        let mut ids: BTreeSet<String> = self.node_ids.iter().cloned().collect();
        ids.extend(self.ground_ids.iter().cloned());
        ids.into_iter().collect()
    }

    /// Returns ids of every component that reports a branch current.
    pub(crate) fn current_component_ids(&self) -> Vec<String> {
        let mut ids: BTreeSet<String> = BTreeSet::new();
        ids.extend(self.resistors.iter().map(|r| r.id.clone()));
        ids.extend(self.capacitors.iter().map(|c| c.id.clone()));
        ids.extend(self.sources.iter().map(|s| s.id.clone()));
        ids.extend(self.switches.iter().map(|s| s.id.clone()));
        ids.extend(self.diodes.iter().map(|d| d.id.clone()));
        ids.into_iter().collect()
    }

    /// Solves the compiled circuit for the requested operating mode.
    pub(crate) fn solve(&self, request: &SolveRequest<'_>) -> Result<SolveResult, SimError> {
        let node_count = self.node_ids.len();
        let source_count = self.sources.len();
        let dim = node_count + source_count;

        let mut base_matrix = vec![0.0; dim * dim];
        let mut base_rhs = vec![0.0; dim];
        for index in 0..node_count {
            base_matrix[index * dim + index] += GMIN_S;
        }
        for resistor in &self.resistors {
            stamp_conductance(
                &mut base_matrix,
                dim,
                resistor.a,
                resistor.b,
                1.0 / resistor.resistance,
            );
        }
        for (index, switch) in self.switches.iter().enumerate() {
            let resistance = if request.switch_states[index] {
                switch.on_resistance
            } else {
                switch.off_resistance
            };
            stamp_conductance(&mut base_matrix, dim, switch.a, switch.b, 1.0 / resistance);
        }
        for (index, source) in self.sources.iter().enumerate() {
            stamp_voltage_source(
                &mut base_matrix,
                &mut base_rhs,
                dim,
                node_count,
                source.pos,
                source.neg,
                index,
                source.voltage,
            );
        }
        for (index, gpio) in self.gpios.iter().enumerate() {
            let state = request.pin_states[index];
            let target_voltage = match state.drive {
                DriveState::HiZ => continue,
                DriveState::DriveHigh => state.logic_voltage_v,
                DriveState::DriveLow => 0.0,
            };
            if let Some(node) = gpio.pad {
                let conductance = 1.0 / PIN_DRIVE_RESISTANCE_OHM;
                base_matrix[node * dim + node] += conductance;
                base_rhs[node] += conductance * target_voltage;
            }
        }
        if let Some(previous_voltages) = request.capacitor_voltages {
            if !request.dt_s.is_finite() || request.dt_s <= 0.0 {
                return Err(SimError::NonFinite {
                    message: "transient time step must be positive and finite".to_owned(),
                });
            }
            for (index, capacitor) in self.capacitors.iter().enumerate() {
                let conductance = capacitor.capacitance / request.dt_s;
                stamp_conductance(&mut base_matrix, dim, capacitor.a, capacitor.b, conductance);
                let offset = conductance * previous_voltages[index];
                if let Some(node) = capacitor.a {
                    base_rhs[node] += offset;
                }
                if let Some(node) = capacitor.b {
                    base_rhs[node] -= offset;
                }
            }
        }

        let diode_count = self.diodes.len();
        let mut diode_states = vec![false; diode_count];
        let mut solution = vec![0.0; dim];
        let mut converged = diode_count == 0;
        for _ in 0..MAX_DIODE_ITERATIONS {
            let mut matrix = base_matrix.clone();
            let mut rhs = base_rhs.clone();
            for (index, diode) in self.diodes.iter().enumerate() {
                if !diode_states[index] {
                    continue;
                }
                let conductance = 1.0 / DIODE_ON_RESISTANCE_OHM;
                stamp_conductance(&mut matrix, dim, diode.anode, diode.cathode, conductance);
                let offset = conductance * diode.forward_voltage;
                if let Some(node) = diode.anode {
                    rhs[node] += offset;
                }
                if let Some(node) = diode.cathode {
                    rhs[node] -= offset;
                }
            }
            solution = solve_dense(dim, &mut matrix, &mut rhs)
                .map_err(|error| map_linear_error(error, request.time_ns))?;
            if diode_count == 0 {
                converged = true;
                break;
            }
            let mut changed = false;
            for (index, diode) in self.diodes.iter().enumerate() {
                let voltage =
                    node_voltage(&solution, diode.anode) - node_voltage(&solution, diode.cathode);
                let on = voltage > diode.forward_voltage;
                if on != diode_states[index] {
                    diode_states[index] = on;
                    changed = true;
                }
            }
            if !changed {
                converged = true;
                break;
            }
        }
        if !converged {
            let component = self
                .diodes
                .first()
                .map_or_else(String::new, |diode| diode.id.clone());
            return Err(SimError::NonConvergent { component });
        }

        let node_voltages = solution[..node_count].to_vec();
        let source_currents = solution[node_count..].to_vec();
        let mut component_currents = BTreeMap::new();
        for resistor in &self.resistors {
            let voltage = node_voltage(&solution, resistor.a) - node_voltage(&solution, resistor.b);
            component_currents.insert(resistor.id.clone(), voltage / resistor.resistance);
        }
        for (index, capacitor) in self.capacitors.iter().enumerate() {
            let current = match request.capacitor_voltages {
                Some(previous) => {
                    let voltage =
                        node_voltage(&solution, capacitor.a) - node_voltage(&solution, capacitor.b);
                    capacitor.capacitance * (voltage - previous[index]) / request.dt_s
                }
                None => 0.0,
            };
            component_currents.insert(capacitor.id.clone(), current);
        }
        for (index, source) in self.sources.iter().enumerate() {
            component_currents.insert(source.id.clone(), source_currents[index]);
        }
        for (index, switch) in self.switches.iter().enumerate() {
            let resistance = if request.switch_states[index] {
                switch.on_resistance
            } else {
                switch.off_resistance
            };
            let voltage = node_voltage(&solution, switch.a) - node_voltage(&solution, switch.b);
            component_currents.insert(switch.id.clone(), voltage / resistance);
        }
        for (index, diode) in self.diodes.iter().enumerate() {
            let current = if diode_states[index] {
                let voltage =
                    node_voltage(&solution, diode.anode) - node_voltage(&solution, diode.cathode);
                (voltage - diode.forward_voltage) / DIODE_ON_RESISTANCE_OHM
            } else {
                0.0
            };
            component_currents.insert(diode.id.clone(), current);
        }

        Ok(SolveResult {
            node_voltages,
            component_currents,
        })
    }
}

/// Returns the voltage of a node (`None` is ground).
pub(crate) fn node_voltage(solution: &[f64], node: Option<usize>) -> f64 {
    node.map_or(0.0, |index| solution[index])
}

fn stamp_conductance(
    matrix: &mut [f64],
    dim: usize,
    node_a: Option<usize>,
    node_b: Option<usize>,
    conductance: f64,
) {
    if let Some(a) = node_a {
        matrix[a * dim + a] += conductance;
    }
    if let Some(b) = node_b {
        matrix[b * dim + b] += conductance;
    }
    if let (Some(a), Some(b)) = (node_a, node_b) {
        matrix[a * dim + b] -= conductance;
        matrix[b * dim + a] -= conductance;
    }
}

#[allow(clippy::too_many_arguments)]
fn stamp_voltage_source(
    matrix: &mut [f64],
    rhs: &mut [f64],
    dim: usize,
    node_count: usize,
    pos: Option<usize>,
    neg: Option<usize>,
    branch: usize,
    voltage: f64,
) {
    let row = node_count + branch;
    if let Some(p) = pos {
        matrix[p * dim + row] += 1.0;
        matrix[row * dim + p] += 1.0;
    }
    if let Some(n) = neg {
        matrix[n * dim + row] -= 1.0;
        matrix[row * dim + n] -= 1.0;
    }
    rhs[row] = voltage;
}

fn map_linear_error(error: LinearError, time_ns: u64) -> SimError {
    match error {
        LinearError::Singular { column } => SimError::Singular { time_ns, column },
        LinearError::NonFinite => SimError::NonFinite {
            message: "linear solve produced a non-finite value".to_owned(),
        },
    }
}
