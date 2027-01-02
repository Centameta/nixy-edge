//! Electrical rules checks (ERC) and schema value validation.
//!
//! Diagnostics mirror `docs/PLAYGROUND_ARCHITECTURE.md` §7.3.6 in the
//! `centameta.com` playground blueprint. The traversal order is deterministic
//! and matches the JavaScript scaffold in `src/playground/contracts.mjs`.

use std::collections::{HashMap, HashSet};
use std::fmt;

use serde::Serialize;

use crate::canonical::format_finite_number;
use crate::schema::{Component, Net, NetKind, Netlist, Probe, Switch, VoltageSource};

/// Severity of an ERC diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    /// Blocks simulation loading.
    Error,
    /// Advisory; shown in the Circuit pane but does not block.
    Warning,
}

impl Severity {
    /// Returns the lowercase schema string for the severity.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
        }
    }
}

/// Stable machine-readable diagnostic code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub enum DiagnosticCode {
    /// Duplicate id across components, nets, and probes.
    #[serde(rename = "E_DUPLICATE_ID")]
    DuplicateId,
    /// Component pin references an undeclared net id.
    #[serde(rename = "E_UNKNOWN_NET")]
    UnknownNet,
    /// A signal net has fewer than two connected pins.
    #[serde(rename = "E_DANGLING_NET")]
    DanglingNet,
    /// A net has no connected pins.
    #[serde(rename = "E_EMPTY_NET")]
    EmptyNet,
    /// No ground net, or the ground net is unconnected.
    #[serde(rename = "E_MISSING_GROUND")]
    MissingGround,
    /// Missing, non-finite, out-of-range quantity or invalid field value.
    #[serde(rename = "E_INVALID_VALUE")]
    InvalidValue,
    /// `mcu_gpio` references an unknown MCU, or the MCU section is absent.
    #[serde(rename = "E_UNKNOWN_MCU")]
    UnknownMcu,
    /// Probe references an unknown target or mismatched component kind.
    #[serde(rename = "E_UNKNOWN_PROBE_TARGET")]
    UnknownProbeTarget,
    /// Conflicting ideal voltage sources or source/rail mismatch.
    #[serde(rename = "E_VOLTAGE_SOURCE_CONFLICT")]
    VoltageSourceConflict,
    /// Zero-resistance path directly between a power net and ground.
    #[serde(rename = "E_POWER_GROUND_SHORT")]
    PowerGroundShort,
    /// Two probes observe the same target with the same kind.
    #[serde(rename = "E_DUPLICATE_PROBE")]
    DuplicateProbe,
    /// A component has no connection to a signal net.
    #[serde(rename = "W_UNUSED_COMPONENT")]
    UnusedComponent,
}

impl DiagnosticCode {
    /// Returns the stable string code.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DuplicateId => "E_DUPLICATE_ID",
            Self::UnknownNet => "E_UNKNOWN_NET",
            Self::DanglingNet => "E_DANGLING_NET",
            Self::EmptyNet => "E_EMPTY_NET",
            Self::MissingGround => "E_MISSING_GROUND",
            Self::InvalidValue => "E_INVALID_VALUE",
            Self::UnknownMcu => "E_UNKNOWN_MCU",
            Self::UnknownProbeTarget => "E_UNKNOWN_PROBE_TARGET",
            Self::VoltageSourceConflict => "E_VOLTAGE_SOURCE_CONFLICT",
            Self::PowerGroundShort => "E_POWER_GROUND_SHORT",
            Self::DuplicateProbe => "E_DUPLICATE_PROBE",
            Self::UnusedComponent => "W_UNUSED_COMPONENT",
        }
    }
}

impl fmt::Display for DiagnosticCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Structured ERC diagnostic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Diagnostic {
    /// Error or warning.
    pub severity: Severity,
    /// Stable machine-readable code.
    pub code: DiagnosticCode,
    /// Human-readable description.
    pub message: String,
    /// Offending component, probe, or MCU id when applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub element_id: Option<String>,
    /// Offending net id when applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub net_id: Option<String>,
}

impl Diagnostic {
    fn error(code: DiagnosticCode, message: impl Into<String>) -> Self {
        Self {
            severity: Severity::Error,
            code,
            message: message.into(),
            element_id: None,
            net_id: None,
        }
    }

    fn warning(code: DiagnosticCode, message: impl Into<String>) -> Self {
        Self {
            severity: Severity::Warning,
            code,
            message: message.into(),
            element_id: None,
            net_id: None,
        }
    }

    fn with_element(mut self, element_id: &str) -> Self {
        self.element_id = Some(element_id.to_owned());
        self
    }

    fn with_net(mut self, net_id: &str) -> Self {
        self.net_id = Some(net_id.to_owned());
        self
    }
}

#[derive(Debug, Clone, Copy)]
enum Bound {
    Positive,
    NonNegative,
}

impl Bound {
    fn describe(self) -> &'static str {
        match self {
            Self::Positive => "> 0",
            Self::NonNegative => ">= 0",
        }
    }
}

fn invalid_value(
    message: String,
    element_id: Option<&str>,
    net_id: Option<&str>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let mut diagnostic = Diagnostic::error(DiagnosticCode::InvalidValue, message);
    if let Some(id) = element_id {
        diagnostic = diagnostic.with_element(id);
    }
    if let Some(id) = net_id {
        diagnostic = diagnostic.with_net(id);
    }
    diagnostics.push(diagnostic);
}

fn check_quantity(
    value: f64,
    bound: Bound,
    path: &str,
    element_id: Option<&str>,
    net_id: Option<&str>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    if !value.is_finite() {
        invalid_value(
            format!("{path}.value must be a finite number"),
            element_id,
            net_id,
            diagnostics,
        );
        return;
    }
    let in_range = match bound {
        Bound::Positive => value > 0.0,
        Bound::NonNegative => value >= 0.0,
    };
    if !in_range {
        invalid_value(
            format!("{path}.value must be {}", bound.describe()),
            element_id,
            net_id,
            diagnostics,
        );
    }
}

fn is_valid_pin_name(pin: &str) -> bool {
    let bytes = pin.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 16
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
}

fn check_component_values(component: &Component, diagnostics: &mut Vec<Diagnostic>) {
    let id = component.id().as_str();
    match component {
        Component::Resistor(resistor) => {
            check_quantity(
                resistor.resistance.value,
                Bound::Positive,
                &format!("{id}.resistance"),
                Some(id),
                None,
                diagnostics,
            );
        }
        Component::Capacitor(capacitor) => {
            check_quantity(
                capacitor.capacitance.value,
                Bound::Positive,
                &format!("{id}.capacitance"),
                Some(id),
                None,
                diagnostics,
            );
            if let Some(voltage) = capacitor.initial_voltage {
                check_quantity(
                    voltage.value,
                    Bound::NonNegative,
                    &format!("{id}.initial_voltage"),
                    Some(id),
                    None,
                    diagnostics,
                );
            }
        }
        Component::VoltageSource(source) => {
            check_quantity(
                source.voltage.value,
                Bound::NonNegative,
                &format!("{id}.voltage"),
                Some(id),
                None,
                diagnostics,
            );
        }
        Component::Switch(switch) => {
            check_switch_values(switch, diagnostics);
        }
        Component::Diode(diode) => {
            if let Some(voltage) = diode.forward_voltage {
                check_quantity(
                    voltage.value,
                    Bound::NonNegative,
                    &format!("{id}.forward_voltage"),
                    Some(id),
                    None,
                    diagnostics,
                );
            }
            if let Some(model) = &diode.model
                && model.is_empty()
            {
                invalid_value(
                    format!("{id}.model must be a non-empty string"),
                    Some(id),
                    None,
                    diagnostics,
                );
            }
        }
        Component::McuGpio(gpio) => {
            if gpio.mcu.is_empty() {
                invalid_value(
                    format!("{id}.mcu must be a non-empty string"),
                    Some(id),
                    None,
                    diagnostics,
                );
            }
            if !is_valid_pin_name(&gpio.pin) {
                invalid_value(
                    format!("{id}.pin must match ^[A-Za-z0-9_]{{1,16}}$"),
                    Some(id),
                    None,
                    diagnostics,
                );
            }
            if let Some(voltage) = gpio.logic_voltage {
                check_quantity(
                    voltage.value,
                    Bound::Positive,
                    &format!("{id}.logic_voltage"),
                    Some(id),
                    None,
                    diagnostics,
                );
            }
        }
    }
}

fn check_switch_values(switch: &Switch, diagnostics: &mut Vec<Diagnostic>) {
    let id = switch.id.as_str();
    if let Some(resistance) = switch.on_resistance {
        check_quantity(
            resistance.value,
            Bound::NonNegative,
            &format!("{id}.on_resistance"),
            Some(id),
            None,
            diagnostics,
        );
    }
    if let Some(resistance) = switch.off_resistance {
        check_quantity(
            resistance.value,
            Bound::Positive,
            &format!("{id}.off_resistance"),
            Some(id),
            None,
            diagnostics,
        );
    }
}

fn check_net_values(net: &Net, diagnostics: &mut Vec<Diagnostic>) {
    let id = net.id.as_str();
    match net.kind {
        NetKind::Power => match &net.voltage {
            Some(voltage) => check_quantity(
                voltage.value,
                Bound::Positive,
                &format!("net \"{id}\".voltage"),
                None,
                Some(id),
                diagnostics,
            ),
            None => invalid_value(
                format!("net \"{id}\".voltage is required for power nets"),
                None,
                Some(id),
                diagnostics,
            ),
        },
        NetKind::Ground | NetKind::Signal => {
            if net.voltage.is_some() {
                invalid_value(
                    format!("net \"{id}\".voltage is only allowed on power nets"),
                    None,
                    Some(id),
                    diagnostics,
                );
            }
        }
    }
}

/// Schema value diagnostics for a parsed or constructed netlist.
pub(crate) fn validate(netlist: &Netlist) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();

    if netlist.components.is_empty() {
        diagnostics.push(Diagnostic::error(
            DiagnosticCode::InvalidValue,
            "components must be a non-empty array",
        ));
    }
    if netlist.nets.is_empty() {
        diagnostics.push(Diagnostic::error(
            DiagnosticCode::InvalidValue,
            "nets must be a non-empty array",
        ));
    }
    if let Some(title) = &netlist.title
        && title.chars().count() > 120
    {
        diagnostics.push(Diagnostic::error(
            DiagnosticCode::InvalidValue,
            "title must be at most 120 characters",
        ));
    }
    if let Some(mcu) = &netlist.mcu {
        let id = mcu.id.as_str();
        if mcu.chip.is_empty() || mcu.chip.chars().count() > 64 {
            invalid_value(
                "mcu.chip must be a non-empty string of at most 64 characters".to_owned(),
                Some(id),
                None,
                &mut diagnostics,
            );
        }
        if mcu.core_clock_hz == 0 {
            invalid_value(
                "mcu.core_clock_hz must be a positive integer".to_owned(),
                Some(id),
                None,
                &mut diagnostics,
            );
        }
    }
    for component in &netlist.components {
        check_component_values(component, &mut diagnostics);
    }
    for net in &netlist.nets {
        check_net_values(net, &mut diagnostics);
    }
    if let Some(layout) = &netlist.layout {
        for (id, position) in layout {
            let element = id.as_str();
            if !position.x.is_finite() {
                invalid_value(
                    format!("layout.{element}.x must be a finite number"),
                    Some(element),
                    None,
                    &mut diagnostics,
                );
            }
            if !position.y.is_finite() {
                invalid_value(
                    format!("layout.{element}.y must be a finite number"),
                    Some(element),
                    None,
                    &mut diagnostics,
                );
            }
            if position
                .rotation
                .is_some_and(|rotation| !rotation.is_finite())
            {
                invalid_value(
                    format!("layout.{element}.rotation must be a finite number"),
                    Some(element),
                    None,
                    &mut diagnostics,
                );
            }
        }
    }
    diagnostics
}

fn register_id<'a>(
    seen: &mut HashMap<&'a str, &'static str>,
    diagnostics: &mut Vec<Diagnostic>,
    id: &'a str,
    place: &'static str,
    is_net: bool,
) {
    if let Some(previous) = seen.get(id) {
        let diagnostic = Diagnostic::error(
            DiagnosticCode::DuplicateId,
            format!("duplicate id \"{id}\" ({place} and {previous})"),
        );
        diagnostics.push(if is_net {
            diagnostic.with_net(id)
        } else {
            diagnostic.with_element(id)
        });
    } else {
        seen.insert(id, place);
    }
}

struct SourceRef<'a> {
    id: &'a str,
    value: f64,
    pos: &'a str,
    neg: &'a str,
}

type NetPins<'a> = HashMap<&'a str, Vec<(&'a str, &'static str)>>;

/// Reports ids that appear more than once across components, nets, and probes.
fn check_duplicate_ids(netlist: &Netlist, diagnostics: &mut Vec<Diagnostic>) {
    let mut seen: HashMap<&str, &'static str> = HashMap::new();
    for component in &netlist.components {
        register_id(
            &mut seen,
            diagnostics,
            component.id().as_str(),
            "component",
            false,
        );
    }
    for net in &netlist.nets {
        register_id(&mut seen, diagnostics, net.id.as_str(), "net", true);
    }
    for probe in &netlist.probes {
        register_id(&mut seen, diagnostics, probe.id().as_str(), "probe", false);
    }
}

/// Builds the net id -> connected `(component id, pin)` map and reports pin
/// references to undeclared nets.
fn collect_net_pins<'a>(
    netlist: &'a Netlist,
    net_by_id: &HashMap<&'a str, &'a Net>,
    diagnostics: &mut Vec<Diagnostic>,
) -> NetPins<'a> {
    let mut net_pins: NetPins<'a> = HashMap::new();
    for net in net_by_id.values() {
        net_pins.insert(net.id.as_str(), Vec::new());
    }
    for component in &netlist.components {
        let component_id = component.id().as_str();
        for (pin, net_id) in component.pins() {
            let net_id = net_id.as_str();
            match net_pins.get_mut(net_id) {
                Some(pins) => pins.push((component_id, pin)),
                None => diagnostics.push(
                    Diagnostic::error(
                        DiagnosticCode::UnknownNet,
                        format!("{component_id}.{pin} references undeclared net \"{net_id}\""),
                    )
                    .with_element(component_id)
                    .with_net(net_id),
                ),
            }
        }
    }
    net_pins
}

/// Reports empty nets and signal nets with fewer than two connected pins.
fn check_net_connections(
    netlist: &Netlist,
    net_pins: &NetPins<'_>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let mut checked_nets: HashSet<&str> = HashSet::new();
    for net in &netlist.nets {
        if !checked_nets.insert(net.id.as_str()) {
            continue;
        }
        let net_id = net.id.as_str();
        let pin_count = net_pins.get(net_id).map_or(0, Vec::len);
        if pin_count == 0 {
            diagnostics.push(
                Diagnostic::error(
                    DiagnosticCode::EmptyNet,
                    format!("net \"{net_id}\" has no connected pins"),
                )
                .with_net(net_id),
            );
        } else if net.kind == NetKind::Signal && pin_count < 2 {
            diagnostics.push(
                Diagnostic::error(
                    DiagnosticCode::DanglingNet,
                    format!("signal net \"{net_id}\" has {pin_count} pin(s); at least 2 required"),
                )
                .with_net(net_id),
            );
        }
    }
}

/// Reports a missing ground net or one that no component pin connects to.
fn check_ground_net(netlist: &Netlist, net_pins: &NetPins<'_>, diagnostics: &mut Vec<Diagnostic>) {
    let ground_nets: Vec<&Net> = netlist
        .nets
        .iter()
        .filter(|net| net.kind == NetKind::Ground)
        .collect();
    if ground_nets.is_empty() {
        diagnostics.push(Diagnostic::error(
            DiagnosticCode::MissingGround,
            "netlist has no ground net",
        ));
    } else if ground_nets
        .iter()
        .all(|net| net_pins.get(net.id.as_str()).map_or(0, Vec::len) == 0)
    {
        diagnostics.push(
            Diagnostic::error(
                DiagnosticCode::MissingGround,
                "ground net is not connected to any component pin",
            )
            .with_net(ground_nets[0].id.as_str()),
        );
    }
}

/// Reports MCU GPIO components that reference an unknown or absent MCU.
fn check_unknown_mcus(netlist: &Netlist, diagnostics: &mut Vec<Diagnostic>) {
    for component in &netlist.components {
        if let Component::McuGpio(gpio) = component {
            let known = netlist
                .mcu
                .as_ref()
                .is_some_and(|mcu| mcu.id.as_str() == gpio.mcu);
            if !known {
                diagnostics.push(
                    Diagnostic::error(
                        DiagnosticCode::UnknownMcu,
                        format!(
                            "{} references unknown mcu \"{}\"",
                            gpio.id.as_str(),
                            gpio.mcu
                        ),
                    )
                    .with_element(gpio.id.as_str()),
                );
            }
        }
    }
}

/// Reports unknown probe targets and duplicate probes on the same target.
fn check_probes(
    netlist: &Netlist,
    net_by_id: &HashMap<&str, &Net>,
    component_by_id: &HashMap<&str, &Component>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let mut probe_targets: HashMap<(&'static str, &str), &str> = HashMap::new();
    for probe in &netlist.probes {
        let kind = probe.kind();
        let probe_id = probe.id().as_str();
        match probe {
            Probe::NetVoltage { id, net } => {
                if !net_by_id.contains_key(net.as_str()) {
                    diagnostics.push(
                        Diagnostic::error(
                            DiagnosticCode::UnknownProbeTarget,
                            format!(
                                "probe \"{}\" references unknown net \"{}\"",
                                id.as_str(),
                                net.as_str()
                            ),
                        )
                        .with_element(id.as_str()),
                    );
                }
            }
            Probe::GpioLevel { id, component } => match component_by_id.get(component.as_str()) {
                None => diagnostics.push(
                    Diagnostic::error(
                        DiagnosticCode::UnknownProbeTarget,
                        format!(
                            "probe \"{}\" references unknown component \"{}\"",
                            id.as_str(),
                            component.as_str()
                        ),
                    )
                    .with_element(id.as_str()),
                ),
                Some(target) => {
                    if !matches!(target, Component::McuGpio(_)) {
                        diagnostics.push(
                            Diagnostic::error(
                                DiagnosticCode::UnknownProbeTarget,
                                format!(
                                    "gpio_level probe \"{}\" must target an mcu_gpio component",
                                    id.as_str()
                                ),
                            )
                            .with_element(id.as_str()),
                        );
                    }
                }
            },
            Probe::Current { id, component } => match component_by_id.get(component.as_str()) {
                None => diagnostics.push(
                    Diagnostic::error(
                        DiagnosticCode::UnknownProbeTarget,
                        format!(
                            "probe \"{}\" references unknown component \"{}\"",
                            id.as_str(),
                            component.as_str()
                        ),
                    )
                    .with_element(id.as_str()),
                ),
                Some(target) => {
                    if matches!(target, Component::McuGpio(_)) {
                        diagnostics.push(
                            Diagnostic::error(
                                DiagnosticCode::UnknownProbeTarget,
                                format!(
                                    "current probe \"{}\" must target a two-terminal component",
                                    id.as_str()
                                ),
                            )
                            .with_element(id.as_str()),
                        );
                    }
                }
            },
        }
        let key = (kind.as_str(), probe.target().as_str());
        if let Some(previous) = probe_targets.get(&key) {
            diagnostics.push(
                Diagnostic::warning(
                    DiagnosticCode::DuplicateProbe,
                    format!("probe \"{probe_id}\" duplicates target of \"{previous}\""),
                )
                .with_element(probe_id),
            );
        } else {
            probe_targets.insert(key, probe_id);
        }
    }
}

/// Reports a voltage source that disagrees with the power rail it connects to.
fn check_source_rail(
    source: &VoltageSource,
    value: f64,
    pos: &str,
    neg: &str,
    net_by_id: &HashMap<&str, &Net>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let pos_net = net_by_id.get(pos).copied();
    let neg_net = net_by_id.get(neg).copied();
    let (rail, other) = if pos_net.is_some_and(|net| net.kind == NetKind::Power) {
        (pos_net, neg_net)
    } else if neg_net.is_some_and(|net| net.kind == NetKind::Power) {
        (neg_net, pos_net)
    } else {
        (None, None)
    };
    if let (Some(rail), Some(other)) = (rail, other)
        && other.kind == NetKind::Ground
        && let Some(rail_voltage) = rail.voltage
        && value.is_finite()
        && rail_voltage.value.is_finite()
    {
        let rail_is_pos = pos_net.is_some_and(|net| net.id == rail.id);
        let expected = if rail_is_pos {
            rail_voltage.value
        } else {
            -rail_voltage.value
        };
        if (value - expected).abs() > 1e-9 {
            diagnostics.push(
                Diagnostic::error(
                    DiagnosticCode::VoltageSourceConflict,
                    format!(
                        "{} ({} V) disagrees with power rail \"{}\" ({} V)",
                        source.id.as_str(),
                        format_finite_number(value),
                        rail.id.as_str(),
                        format_finite_number(rail_voltage.value)
                    ),
                )
                .with_element(source.id.as_str())
                .with_net(rail.id.as_str()),
            );
        }
    }
}

/// Reports conflicting voltage sources and sources that disagree with rails.
fn check_voltage_sources(
    netlist: &Netlist,
    net_by_id: &HashMap<&str, &Net>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let mut source_by_pair: HashMap<(&str, &str), SourceRef<'_>> = HashMap::new();
    for component in &netlist.components {
        let Component::VoltageSource(source) = component else {
            continue;
        };
        let pos = source.pins.pos.as_str();
        let neg = source.pins.neg.as_str();
        let pair = if pos <= neg { (pos, neg) } else { (neg, pos) };
        let value = source.voltage.value;
        if let Some(previous) = source_by_pair.get(&pair) {
            if previous.value != value || previous.pos != pos || previous.neg != neg {
                diagnostics.push(
                    Diagnostic::error(
                        DiagnosticCode::VoltageSourceConflict,
                        format!(
                            "{} conflicts with {} across nets \"{}\" and \"{}\"",
                            source.id.as_str(),
                            previous.id,
                            pos,
                            neg
                        ),
                    )
                    .with_element(source.id.as_str()),
                );
            }
        } else {
            source_by_pair.insert(
                pair,
                SourceRef {
                    id: source.id.as_str(),
                    value,
                    pos,
                    neg,
                },
            );
        }
        check_source_rail(source, value, pos, neg, net_by_id, diagnostics);
    }
}

/// Reports zero-resistance paths between a power net and a ground net.
fn check_power_ground_shorts(netlist: &Netlist, diagnostics: &mut Vec<Diagnostic>) {
    let power_ids: HashSet<&str> = netlist
        .nets
        .iter()
        .filter(|net| net.kind == NetKind::Power)
        .map(|net| net.id.as_str())
        .collect();
    let ground_ids: HashSet<&str> = netlist
        .nets
        .iter()
        .filter(|net| net.kind == NetKind::Ground)
        .map(|net| net.id.as_str())
        .collect();
    for component in &netlist.components {
        let zero_resistance = match component {
            Component::Switch(switch) => {
                switch.closed && switch.on_resistance.map_or(0.01, |r| r.value) == 0.0
            }
            Component::Resistor(resistor) => resistor.resistance.value == 0.0,
            _ => false,
        };
        if !zero_resistance {
            continue;
        }
        let pins = component.pins();
        let touches_power = pins
            .iter()
            .any(|(_, net_id)| power_ids.contains(net_id.as_str()));
        let touches_ground = pins
            .iter()
            .any(|(_, net_id)| ground_ids.contains(net_id.as_str()));
        if touches_power && touches_ground {
            diagnostics.push(
                Diagnostic::error(
                    DiagnosticCode::PowerGroundShort,
                    format!(
                        "{} creates a zero-resistance path between power and ground",
                        component.id().as_str()
                    ),
                )
                .with_element(component.id().as_str()),
            );
        }
    }
}

/// Warns about components that connect to no signal net.
fn check_unused_components(
    netlist: &Netlist,
    net_by_id: &HashMap<&str, &Net>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    for component in &netlist.components {
        if matches!(component, Component::McuGpio(_)) {
            continue;
        }
        let touches_signal = component.pins().iter().any(|(_, net_id)| {
            net_by_id
                .get(net_id.as_str())
                .is_some_and(|net| net.kind == NetKind::Signal)
        });
        if !touches_signal {
            diagnostics.push(
                Diagnostic::warning(
                    DiagnosticCode::UnusedComponent,
                    format!(
                        "{} is not connected to any signal net",
                        component.id().as_str()
                    ),
                )
                .with_element(component.id().as_str()),
            );
        }
    }
}

/// Runs schema validation and electrical rules checks.
pub(crate) fn run(netlist: &Netlist) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();

    check_duplicate_ids(netlist, &mut diagnostics);

    let mut net_by_id: HashMap<&str, &Net> = HashMap::new();
    for net in &netlist.nets {
        net_by_id.entry(net.id.as_str()).or_insert(net);
    }
    let mut component_by_id: HashMap<&str, &Component> = HashMap::new();
    for component in &netlist.components {
        component_by_id
            .entry(component.id().as_str())
            .or_insert(component);
    }

    let net_pins = collect_net_pins(netlist, &net_by_id, &mut diagnostics);
    check_net_connections(netlist, &net_pins, &mut diagnostics);
    check_ground_net(netlist, &net_pins, &mut diagnostics);
    check_unknown_mcus(netlist, &mut diagnostics);
    diagnostics.extend(validate(netlist));
    check_probes(netlist, &net_by_id, &component_by_id, &mut diagnostics);
    check_voltage_sources(netlist, &net_by_id, &mut diagnostics);
    check_power_ground_shorts(netlist, &mut diagnostics);
    check_unused_components(netlist, &net_by_id, &mut diagnostics);

    diagnostics
}
