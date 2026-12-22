//! Declarative Circuit Netlist 1.0 types with strict deserialization.
//!
//! The JSON shape follows `docs/PLAYGROUND_ARCHITECTURE.md` §7.3 in the
//! `centameta.com` playground blueprint. Deserialization rejects unknown
//! fields, `null` for optional fields, unknown component/probe/net kinds,
//! wrong quantity units, and identifiers outside their schema pattern.
//! Semantic constraints (value ranges, references, connectivity) are reported
//! by [`Netlist::validate`] and [`Netlist::erc`].

use std::collections::BTreeMap;

use serde::Deserialize;
use serde::de::{self, DeserializeOwned, Deserializer};

use crate::canonical::{self, CanonicalError};
use crate::erc::{self, Diagnostic};
use crate::id::{ElementId, NetlistId};
use crate::quantity::{Capacitance, Resistance, Voltage};

fn deserialize_present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

fn missing(field: &str) -> String {
    format!("missing field `{field}`")
}

/// Schema version understood by this crate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SchemaVersion {
    /// Circuit Netlist schema `"1.0"`.
    V1_0,
}

impl SchemaVersion {
    /// Canonical schema version string.
    pub const V1_0_STR: &'static str = "1.0";

    /// Returns the canonical version string.
    pub const fn as_str(self) -> &'static str {
        Self::V1_0_STR
    }
}

impl<'de> Deserialize<'de> for SchemaVersion {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        if value == Self::V1_0_STR {
            Ok(Self::V1_0)
        } else {
            Err(de::Error::custom(format!(
                "schema_version must be {:?} (got {value:?})",
                Self::V1_0_STR
            )))
        }
    }
}

/// Microcontroller descriptor referenced by `mcu_gpio` components.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mcu {
    /// Element identifier for the MCU.
    pub id: ElementId,
    /// Chip or board descriptor name, for example `stm32f401`.
    pub chip: String,
    /// Core clock in hertz; must be positive.
    pub core_clock_hz: u32,
}

/// Pins of a two-terminal component (`a`, `b`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TwoTerminalPins {
    /// First terminal's net id.
    pub a: ElementId,
    /// Second terminal's net id.
    pub b: ElementId,
}

/// Pins of a voltage source (`pos`, `neg`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VoltageSourcePins {
    /// Positive terminal's net id.
    pub pos: ElementId,
    /// Negative terminal's net id.
    pub neg: ElementId,
}

/// Pins of a diode (`anode`, `cathode`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiodePins {
    /// Anode net id.
    pub anode: ElementId,
    /// Cathode net id.
    pub cathode: ElementId,
}

/// Pins of an MCU GPIO binding (`pad`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GpioPins {
    /// Net id connected to the MCU pad.
    pub pad: ElementId,
}

/// Signal direction of an MCU GPIO binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GpioDirection {
    /// Digital input.
    Input,
    /// Digital output.
    Output,
    /// Analog input sampled by the MCU.
    AnalogInput,
    /// Digital input or output.
    Bidirectional,
}

impl GpioDirection {
    /// Returns the schema string for the direction.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Input => "input",
            Self::Output => "output",
            Self::AnalogInput => "analog_input",
            Self::Bidirectional => "bidirectional",
        }
    }
}

/// Discriminant of a [`Component`] variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComponentKind {
    /// Two-terminal linear resistor.
    Resistor,
    /// Two-terminal capacitor.
    Capacitor,
    /// Independent ideal voltage source.
    VoltageSource,
    /// Two-terminal switch.
    Switch,
    /// Two-terminal diode.
    Diode,
    /// MCU pad binding.
    McuGpio,
}

impl ComponentKind {
    /// Returns the schema string for the component kind.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Resistor => "resistor",
            Self::Capacitor => "capacitor",
            Self::VoltageSource => "voltage_source",
            Self::Switch => "switch",
            Self::Diode => "diode",
            Self::McuGpio => "mcu_gpio",
        }
    }
}

/// A placed resistor.
#[derive(Debug, Clone, PartialEq)]
pub struct Resistor {
    /// Element identifier.
    pub id: ElementId,
    /// Resistance in ohms; must be positive.
    pub resistance: Resistance,
    /// Terminal-to-net mapping.
    pub pins: TwoTerminalPins,
}

/// A placed capacitor.
#[derive(Debug, Clone, PartialEq)]
pub struct Capacitor {
    /// Element identifier.
    pub id: ElementId,
    /// Capacitance in farads; must be positive.
    pub capacitance: Capacitance,
    /// Optional initial voltage in volts; must be non-negative.
    pub initial_voltage: Option<Voltage>,
    /// Terminal-to-net mapping.
    pub pins: TwoTerminalPins,
}

/// A placed independent ideal voltage source.
#[derive(Debug, Clone, PartialEq)]
pub struct VoltageSource {
    /// Element identifier.
    pub id: ElementId,
    /// Source voltage in volts; must be non-negative.
    pub voltage: Voltage,
    /// Positive and negative terminal nets.
    pub pins: VoltageSourcePins,
}

/// A placed switch.
#[derive(Debug, Clone, PartialEq)]
pub struct Switch {
    /// Element identifier.
    pub id: ElementId,
    /// Whether the switch is closed.
    pub closed: bool,
    /// Optional closed-state resistance in ohms (defaults to `0.01`); may be
    /// zero.
    pub on_resistance: Option<Resistance>,
    /// Optional open-state resistance in ohms (defaults to `1e12`); must be
    /// positive.
    pub off_resistance: Option<Resistance>,
    /// Terminal-to-net mapping.
    pub pins: TwoTerminalPins,
}

/// A placed diode.
#[derive(Debug, Clone, PartialEq)]
pub struct Diode {
    /// Element identifier.
    pub id: ElementId,
    /// Optional forward voltage in volts (defaults to `0.7`); must be
    /// non-negative.
    pub forward_voltage: Option<Voltage>,
    /// Optional diode model name; when present it must not be empty.
    pub model: Option<String>,
    /// Anode and cathode nets.
    pub pins: DiodePins,
}

/// A placed MCU GPIO pad binding.
#[derive(Debug, Clone, PartialEq)]
pub struct McuGpio {
    /// Element identifier.
    pub id: ElementId,
    /// Referenced MCU id; must match the netlist `mcu.id`.
    pub mcu: String,
    /// MCU pin name, for example `PA5`.
    pub pin: String,
    /// Signal direction.
    pub direction: GpioDirection,
    /// Optional logic voltage in volts; must be positive.
    pub logic_voltage: Option<Voltage>,
    /// Pad-to-net mapping.
    pub pins: GpioPins,
}

/// A placed circuit component.
#[derive(Debug, Clone, PartialEq)]
pub enum Component {
    /// Resistor component.
    Resistor(Resistor),
    /// Capacitor component.
    Capacitor(Capacitor),
    /// Independent ideal voltage source.
    VoltageSource(VoltageSource),
    /// Switch component.
    Switch(Switch),
    /// Diode component.
    Diode(Diode),
    /// MCU GPIO binding.
    McuGpio(McuGpio),
}

impl Component {
    /// Returns the component identifier.
    pub fn id(&self) -> &ElementId {
        match self {
            Self::Resistor(component) => &component.id,
            Self::Capacitor(component) => &component.id,
            Self::VoltageSource(component) => &component.id,
            Self::Switch(component) => &component.id,
            Self::Diode(component) => &component.id,
            Self::McuGpio(component) => &component.id,
        }
    }

    /// Returns the component kind discriminant.
    pub fn kind(&self) -> ComponentKind {
        match self {
            Self::Resistor(_) => ComponentKind::Resistor,
            Self::Capacitor(_) => ComponentKind::Capacitor,
            Self::VoltageSource(_) => ComponentKind::VoltageSource,
            Self::Switch(_) => ComponentKind::Switch,
            Self::Diode(_) => ComponentKind::Diode,
            Self::McuGpio(_) => ComponentKind::McuGpio,
        }
    }

    /// Returns the component's `(pin name, net id)` pairs in schema order.
    pub fn pins(&self) -> Vec<(&'static str, &ElementId)> {
        match self {
            Self::Resistor(component) => vec![("a", &component.pins.a), ("b", &component.pins.b)],
            Self::Capacitor(component) => {
                vec![("a", &component.pins.a), ("b", &component.pins.b)]
            }
            Self::VoltageSource(component) => {
                vec![("pos", &component.pins.pos), ("neg", &component.pins.neg)]
            }
            Self::Switch(component) => vec![("a", &component.pins.a), ("b", &component.pins.b)],
            Self::Diode(component) => vec![
                ("anode", &component.pins.anode),
                ("cathode", &component.pins.cathode),
            ],
            Self::McuGpio(component) => vec![("pad", &component.pins.pad)],
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawComponent {
    id: ElementId,
    kind: ComponentKind,
    #[serde(default, deserialize_with = "deserialize_present")]
    resistance: Option<Resistance>,
    #[serde(default, deserialize_with = "deserialize_present")]
    capacitance: Option<Capacitance>,
    #[serde(default, deserialize_with = "deserialize_present")]
    initial_voltage: Option<Voltage>,
    #[serde(default, deserialize_with = "deserialize_present")]
    voltage: Option<Voltage>,
    #[serde(default, deserialize_with = "deserialize_present")]
    closed: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_present")]
    on_resistance: Option<Resistance>,
    #[serde(default, deserialize_with = "deserialize_present")]
    off_resistance: Option<Resistance>,
    #[serde(default, deserialize_with = "deserialize_present")]
    forward_voltage: Option<Voltage>,
    #[serde(default, deserialize_with = "deserialize_present")]
    model: Option<String>,
    #[serde(default, deserialize_with = "deserialize_present")]
    mcu: Option<String>,
    #[serde(default, deserialize_with = "deserialize_present")]
    pin: Option<String>,
    #[serde(default, deserialize_with = "deserialize_present")]
    direction: Option<GpioDirection>,
    #[serde(default, deserialize_with = "deserialize_present")]
    logic_voltage: Option<Voltage>,
    pins: serde_json::Value,
}

fn parse_pins<T: DeserializeOwned>(pins: serde_json::Value, id: &ElementId) -> Result<T, String> {
    serde_json::from_value(pins)
        .map_err(|error| format!("invalid pins for component `{}`: {error}", id.as_str()))
}

impl RawComponent {
    fn reject_unexpected(&self, allowed: &[&str]) -> Result<(), String> {
        let present = [
            ("resistance", self.resistance.is_some()),
            ("capacitance", self.capacitance.is_some()),
            ("initial_voltage", self.initial_voltage.is_some()),
            ("voltage", self.voltage.is_some()),
            ("closed", self.closed.is_some()),
            ("on_resistance", self.on_resistance.is_some()),
            ("off_resistance", self.off_resistance.is_some()),
            ("forward_voltage", self.forward_voltage.is_some()),
            ("model", self.model.is_some()),
            ("mcu", self.mcu.is_some()),
            ("pin", self.pin.is_some()),
            ("direction", self.direction.is_some()),
            ("logic_voltage", self.logic_voltage.is_some()),
        ];
        for (name, is_present) in present {
            if is_present && !allowed.contains(&name) {
                return Err(format!(
                    "unknown field `{name}` for component kind `{}`",
                    self.kind.as_str()
                ));
            }
        }
        Ok(())
    }

    fn into_component(self) -> Result<Component, String> {
        match self.kind {
            ComponentKind::Resistor => {
                self.reject_unexpected(&["resistance"])?;
                let RawComponent {
                    id,
                    resistance,
                    pins,
                    ..
                } = self;
                let resistance = resistance.ok_or_else(|| missing("resistance"))?;
                let pins = parse_pins(pins, &id)?;
                Ok(Component::Resistor(Resistor {
                    id,
                    resistance,
                    pins,
                }))
            }
            ComponentKind::Capacitor => {
                self.reject_unexpected(&["capacitance", "initial_voltage"])?;
                let RawComponent {
                    id,
                    capacitance,
                    initial_voltage,
                    pins,
                    ..
                } = self;
                let capacitance = capacitance.ok_or_else(|| missing("capacitance"))?;
                let pins = parse_pins(pins, &id)?;
                Ok(Component::Capacitor(Capacitor {
                    id,
                    capacitance,
                    initial_voltage,
                    pins,
                }))
            }
            ComponentKind::VoltageSource => {
                self.reject_unexpected(&["voltage"])?;
                let RawComponent {
                    id, voltage, pins, ..
                } = self;
                let voltage = voltage.ok_or_else(|| missing("voltage"))?;
                let pins = parse_pins(pins, &id)?;
                Ok(Component::VoltageSource(VoltageSource {
                    id,
                    voltage,
                    pins,
                }))
            }
            ComponentKind::Switch => {
                self.reject_unexpected(&["closed", "on_resistance", "off_resistance"])?;
                let RawComponent {
                    id,
                    closed,
                    on_resistance,
                    off_resistance,
                    pins,
                    ..
                } = self;
                let closed = closed.ok_or_else(|| missing("closed"))?;
                let pins = parse_pins(pins, &id)?;
                Ok(Component::Switch(Switch {
                    id,
                    closed,
                    on_resistance,
                    off_resistance,
                    pins,
                }))
            }
            ComponentKind::Diode => {
                self.reject_unexpected(&["forward_voltage", "model"])?;
                let RawComponent {
                    id,
                    forward_voltage,
                    model,
                    pins,
                    ..
                } = self;
                let pins = parse_pins(pins, &id)?;
                Ok(Component::Diode(Diode {
                    id,
                    forward_voltage,
                    model,
                    pins,
                }))
            }
            ComponentKind::McuGpio => {
                self.reject_unexpected(&["mcu", "pin", "direction", "logic_voltage"])?;
                let RawComponent {
                    id,
                    mcu,
                    pin,
                    direction,
                    logic_voltage,
                    pins,
                    ..
                } = self;
                let mcu = mcu.ok_or_else(|| missing("mcu"))?;
                let pin = pin.ok_or_else(|| missing("pin"))?;
                let direction = direction.ok_or_else(|| missing("direction"))?;
                let pins = parse_pins(pins, &id)?;
                Ok(Component::McuGpio(McuGpio {
                    id,
                    mcu,
                    pin,
                    direction,
                    logic_voltage,
                    pins,
                }))
            }
        }
    }
}

impl<'de> Deserialize<'de> for Component {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        RawComponent::deserialize(deserializer)?
            .into_component()
            .map_err(de::Error::custom)
    }
}

/// Kind of an electrical net.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetKind {
    /// Reference ground node.
    Ground,
    /// Named supply rail with a positive nominal voltage.
    Power,
    /// Any other electrical node.
    Signal,
}

impl NetKind {
    /// Returns the schema string for the net kind.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ground => "ground",
            Self::Power => "power",
            Self::Signal => "signal",
        }
    }
}

/// A named electrical net.
#[derive(Debug, Clone, PartialEq)]
pub struct Net {
    /// Net identifier.
    pub id: ElementId,
    /// Net role.
    pub kind: NetKind,
    /// Nominal voltage for `power` nets; `None` for ground and signal nets.
    pub voltage: Option<Voltage>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawNet {
    id: ElementId,
    kind: NetKind,
    #[serde(default, deserialize_with = "deserialize_present")]
    voltage: Option<Voltage>,
}

impl RawNet {
    fn into_net(self) -> Result<Net, String> {
        let RawNet { id, kind, voltage } = self;
        match kind {
            NetKind::Power => {
                let voltage = voltage.ok_or_else(|| missing("voltage"))?;
                Ok(Net {
                    id,
                    kind,
                    voltage: Some(voltage),
                })
            }
            NetKind::Ground | NetKind::Signal => {
                if voltage.is_some() {
                    return Err(format!(
                        "unknown field `voltage` for {} net `{}`",
                        kind.as_str(),
                        id.as_str()
                    ));
                }
                Ok(Net {
                    id,
                    kind,
                    voltage: None,
                })
            }
        }
    }
}

impl<'de> Deserialize<'de> for Net {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        RawNet::deserialize(deserializer)?
            .into_net()
            .map_err(de::Error::custom)
    }
}

/// Kind of a probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeKind {
    /// Analog net voltage versus ground (`V`).
    NetVoltage,
    /// Digital logic level of an MCU pad (`logic`).
    GpioLevel,
    /// Current through a component (`A`).
    Current,
}

impl ProbeKind {
    /// Returns the schema string for the probe kind.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NetVoltage => "net_voltage",
            Self::GpioLevel => "gpio_level",
            Self::Current => "current",
        }
    }

    /// Returns the unit required for this probe kind.
    pub const fn unit(self) -> &'static str {
        match self {
            Self::NetVoltage => "V",
            Self::GpioLevel => "logic",
            Self::Current => "A",
        }
    }
}

/// A probe definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    /// Analog net voltage probe (`unit: "V"`).
    NetVoltage {
        /// Probe identifier.
        id: ElementId,
        /// Target net id.
        net: ElementId,
    },
    /// Digital GPIO level probe (`unit: "logic"`).
    GpioLevel {
        /// Probe identifier.
        id: ElementId,
        /// Target `mcu_gpio` component id.
        component: ElementId,
    },
    /// Component current probe (`unit: "A"`).
    Current {
        /// Probe identifier.
        id: ElementId,
        /// Target two-terminal component id.
        component: ElementId,
    },
}

impl Probe {
    /// Returns the probe identifier.
    pub fn id(&self) -> &ElementId {
        match self {
            Self::NetVoltage { id, .. } | Self::GpioLevel { id, .. } | Self::Current { id, .. } => {
                id
            }
        }
    }

    /// Returns the probe kind discriminant.
    pub fn kind(&self) -> ProbeKind {
        match self {
            Self::NetVoltage { .. } => ProbeKind::NetVoltage,
            Self::GpioLevel { .. } => ProbeKind::GpioLevel,
            Self::Current { .. } => ProbeKind::Current,
        }
    }

    /// Returns the schema unit string for the probe.
    pub fn unit(&self) -> &'static str {
        self.kind().unit()
    }

    /// Returns the probed net or component id.
    pub fn target(&self) -> &ElementId {
        match self {
            Self::NetVoltage { net, .. } => net,
            Self::GpioLevel { component, .. } | Self::Current { component, .. } => component,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProbe {
    id: ElementId,
    kind: ProbeKind,
    #[serde(default, deserialize_with = "deserialize_present")]
    net: Option<ElementId>,
    #[serde(default, deserialize_with = "deserialize_present")]
    component: Option<ElementId>,
    unit: String,
}

impl RawProbe {
    fn into_probe(self) -> Result<Probe, String> {
        let RawProbe {
            id,
            kind,
            net,
            component,
            unit,
        } = self;
        if unit != kind.unit() {
            return Err(format!(
                "probe unit must be {:?} for kind `{}` (got {unit:?})",
                kind.unit(),
                kind.as_str()
            ));
        }
        match kind {
            ProbeKind::NetVoltage => {
                if component.is_some() {
                    return Err(format!(
                        "unknown field `component` for probe kind `{}`",
                        kind.as_str()
                    ));
                }
                let net = net.ok_or_else(|| missing("net"))?;
                Ok(Probe::NetVoltage { id, net })
            }
            ProbeKind::GpioLevel | ProbeKind::Current => {
                if net.is_some() {
                    return Err(format!(
                        "unknown field `net` for probe kind `{}`",
                        kind.as_str()
                    ));
                }
                let component = component.ok_or_else(|| missing("component"))?;
                if kind == ProbeKind::GpioLevel {
                    Ok(Probe::GpioLevel { id, component })
                } else {
                    Ok(Probe::Current { id, component })
                }
            }
        }
    }
}

impl<'de> Deserialize<'de> for Probe {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        RawProbe::deserialize(deserializer)?
            .into_probe()
            .map_err(de::Error::custom)
    }
}

/// UI-only layout hint for a component.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LayoutPosition {
    /// Horizontal canvas coordinate.
    pub x: f64,
    /// Vertical canvas coordinate.
    pub y: f64,
    /// Optional rotation in degrees.
    #[serde(default, deserialize_with = "deserialize_present")]
    pub rotation: Option<f64>,
}

/// Versioned declarative circuit netlist (schema `"1.0"`).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Netlist {
    /// Schema version; must be `"1.0"`.
    pub schema_version: SchemaVersion,
    /// Document identifier matching `[a-z0-9][a-z0-9-]{0,63}`.
    pub id: NetlistId,
    /// Optional display title of at most 120 characters.
    #[serde(default, deserialize_with = "deserialize_present")]
    pub title: Option<String>,
    /// Optional MCU descriptor; required when any `mcu_gpio` component exists.
    #[serde(default, deserialize_with = "deserialize_present")]
    pub mcu: Option<Mcu>,
    /// Components, sorted by id in canonical form.
    pub components: Vec<Component>,
    /// Nets, sorted by id in canonical form.
    pub nets: Vec<Net>,
    /// Probes, sorted by id in canonical form; defaults to empty when omitted.
    #[serde(default)]
    pub probes: Vec<Probe>,
    /// Optional UI-only layout hints keyed by component id.
    #[serde(default, deserialize_with = "deserialize_present")]
    pub layout: Option<BTreeMap<ElementId, LayoutPosition>>,
}

impl Netlist {
    /// Parses a netlist from strict Circuit Netlist 1.0 JSON.
    ///
    /// Rejects unknown fields, `null` optional fields, wrong schema versions,
    /// unknown kinds, wrong quantity units, invalid identifier patterns, and
    /// wrong pin sets. Semantic checks are available through [`Self::validate`]
    /// and [`Self::erc`].
    pub fn from_json_str(json: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(json)
    }

    /// Returns a copy with components, nets, and probes sorted by id.
    pub fn canonicalized(&self) -> Self {
        let mut copy = self.clone();
        copy.canonicalize();
        copy
    }

    /// Sorts components, nets, and probes by id in place.
    pub fn canonicalize(&mut self) {
        self.components.sort_by(|a, b| a.id().cmp(b.id()));
        self.nets.sort_by(|a, b| a.id.cmp(&b.id));
        self.probes.sort_by(|a, b| a.id().cmp(b.id()));
    }

    /// Serializes the netlist to canonical Circuit Netlist 1.0 JSON.
    ///
    /// Output is UTF-8 with 2-space indentation and a trailing newline, with
    /// schema field order, arrays sorted by id, layout keys sorted
    /// lexicographically, and numbers formatted like ECMAScript
    /// `JSON.stringify`.
    pub fn to_canonical_json(&self) -> Result<String, CanonicalError> {
        canonical::to_canonical_json(self)
    }

    /// Runs schema value validation and returns structured diagnostics.
    pub fn validate(&self) -> Vec<Diagnostic> {
        erc::validate(self)
    }

    /// Runs schema validation and electrical rules checks.
    ///
    /// Diagnostics are returned in a deterministic order and include
    /// `severity`, `code`, `message`, and the offending element/net ids when
    /// applicable.
    pub fn erc(&self) -> Vec<Diagnostic> {
        erc::run(self)
    }

    /// Returns whether ERC reports no error-severity diagnostics.
    pub fn is_erc_clean(&self) -> bool {
        self.erc()
            .iter()
            .all(|diagnostic| diagnostic.severity != erc::Severity::Error)
    }
}
