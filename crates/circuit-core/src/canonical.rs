//! Canonical deterministic JSON serialization for Circuit Netlist 1.0.
//!
//! Output follows `docs/PLAYGROUND_ARCHITECTURE.md` §7.3.5: UTF-8 JSON with
//! 2-space indentation and a trailing newline, schema field order, arrays
//! sorted by id, layout keys sorted lexicographically, and numbers formatted
//! like ECMAScript `JSON.stringify` (so Rust and browser canonicalizers agree
//! byte for byte).

use std::fmt;

use crate::quantity::{Capacitance, Resistance, Voltage};
use crate::schema::{Component, Net, Netlist, Probe};

/// Error returned when a netlist cannot be serialized canonically.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalError {
    message: &'static str,
}

impl CanonicalError {
    fn non_finite() -> Self {
        Self {
            message: "non-finite number cannot be serialized as JSON",
        }
    }
}

impl fmt::Display for CanonicalError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message)
    }
}

impl std::error::Error for CanonicalError {}

enum Json<'a> {
    Bool(bool),
    Number(f64),
    String(&'a str),
    Array(Vec<Json<'a>>),
    Object(Vec<(&'a str, Json<'a>)>),
}

/// Serializes a netlist to canonical Circuit Netlist 1.0 JSON.
pub(crate) fn to_canonical_json(netlist: &Netlist) -> Result<String, CanonicalError> {
    let value = netlist_json(netlist);
    let mut output = String::new();
    write_json(&value, 0, &mut output)?;
    output.push('\n');
    Ok(output)
}

fn netlist_json<'a>(netlist: &'a Netlist) -> Json<'a> {
    let mut fields: Vec<(&'a str, Json<'a>)> = Vec::new();
    fields.push((
        "schema_version",
        Json::String(netlist.schema_version.as_str()),
    ));
    fields.push(("id", Json::String(netlist.id.as_str())));
    if let Some(title) = &netlist.title {
        fields.push(("title", Json::String(title.as_str())));
    }
    if let Some(mcu) = &netlist.mcu {
        fields.push((
            "mcu",
            Json::Object(vec![
                ("id", Json::String(mcu.id.as_str())),
                ("chip", Json::String(mcu.chip.as_str())),
                ("core_clock_hz", Json::Number(f64::from(mcu.core_clock_hz))),
            ]),
        ));
    }

    let mut components: Vec<&'a Component> = netlist.components.iter().collect();
    components.sort_by(|left, right| left.id().cmp(right.id()));
    fields.push((
        "components",
        Json::Array(components.into_iter().map(component_json).collect()),
    ));

    let mut nets: Vec<&'a Net> = netlist.nets.iter().collect();
    nets.sort_by(|left, right| left.id.cmp(&right.id));
    fields.push((
        "nets",
        Json::Array(nets.into_iter().map(net_json).collect()),
    ));

    let mut probes: Vec<&'a Probe> = netlist.probes.iter().collect();
    probes.sort_by(|left, right| left.id().cmp(right.id()));
    fields.push((
        "probes",
        Json::Array(probes.into_iter().map(probe_json).collect()),
    ));

    if let Some(layout) = &netlist.layout {
        let mut entries: Vec<(&'a str, Json<'a>)> = layout
            .iter()
            .map(|(id, position)| {
                let mut position_fields: Vec<(&'a str, Json<'a>)> = vec![
                    ("x", Json::Number(position.x)),
                    ("y", Json::Number(position.y)),
                ];
                if let Some(rotation) = position.rotation {
                    position_fields.push(("rotation", Json::Number(rotation)));
                }
                (id.as_str(), Json::Object(position_fields))
            })
            .collect();
        entries.sort_by(|left, right| left.0.cmp(right.0));
        fields.push(("layout", Json::Object(entries)));
    }

    Json::Object(fields)
}

fn component_json<'a>(component: &'a Component) -> Json<'a> {
    let mut fields: Vec<(&'a str, Json<'a>)> = Vec::new();
    fields.push(("id", Json::String(component.id().as_str())));
    fields.push(("kind", Json::String(component.kind().as_str())));
    match component {
        Component::Resistor(resistor) => {
            fields.push((
                "resistance",
                quantity_json(resistor.resistance.value, Resistance::UNIT),
            ));
            fields.push((
                "pins",
                pins_json(&[("a", &resistor.pins.a), ("b", &resistor.pins.b)]),
            ));
        }
        Component::Capacitor(capacitor) => {
            fields.push((
                "capacitance",
                quantity_json(capacitor.capacitance.value, Capacitance::UNIT),
            ));
            if let Some(voltage) = capacitor.initial_voltage {
                fields.push((
                    "initial_voltage",
                    quantity_json(voltage.value, Voltage::UNIT),
                ));
            }
            fields.push((
                "pins",
                pins_json(&[("a", &capacitor.pins.a), ("b", &capacitor.pins.b)]),
            ));
        }
        Component::VoltageSource(source) => {
            fields.push((
                "voltage",
                quantity_json(source.voltage.value, Voltage::UNIT),
            ));
            fields.push((
                "pins",
                pins_json(&[("pos", &source.pins.pos), ("neg", &source.pins.neg)]),
            ));
        }
        Component::Switch(switch) => {
            fields.push(("closed", Json::Bool(switch.closed)));
            if let Some(resistance) = switch.on_resistance {
                fields.push((
                    "on_resistance",
                    quantity_json(resistance.value, Resistance::UNIT),
                ));
            }
            if let Some(resistance) = switch.off_resistance {
                fields.push((
                    "off_resistance",
                    quantity_json(resistance.value, Resistance::UNIT),
                ));
            }
            fields.push((
                "pins",
                pins_json(&[("a", &switch.pins.a), ("b", &switch.pins.b)]),
            ));
        }
        Component::Diode(diode) => {
            if let Some(voltage) = diode.forward_voltage {
                fields.push((
                    "forward_voltage",
                    quantity_json(voltage.value, Voltage::UNIT),
                ));
            }
            if let Some(model) = &diode.model {
                fields.push(("model", Json::String(model.as_str())));
            }
            fields.push((
                "pins",
                pins_json(&[
                    ("anode", &diode.pins.anode),
                    ("cathode", &diode.pins.cathode),
                ]),
            ));
        }
        Component::McuGpio(gpio) => {
            fields.push(("mcu", Json::String(gpio.mcu.as_str())));
            fields.push(("pin", Json::String(gpio.pin.as_str())));
            fields.push(("direction", Json::String(gpio.direction.as_str())));
            if let Some(voltage) = gpio.logic_voltage {
                fields.push(("logic_voltage", quantity_json(voltage.value, Voltage::UNIT)));
            }
            fields.push(("pins", pins_json(&[("pad", &gpio.pins.pad)])));
        }
    }
    Json::Object(fields)
}

fn quantity_json<'a>(value: f64, unit: &'static str) -> Json<'a> {
    Json::Object(vec![
        ("value", Json::Number(value)),
        ("unit", Json::String(unit)),
    ])
}

fn pins_json<'a>(pins: &[(&'static str, &'a crate::id::ElementId)]) -> Json<'a> {
    Json::Object(
        pins.iter()
            .map(|(name, net)| (*name, Json::String(net.as_str())))
            .collect(),
    )
}

fn net_json<'a>(net: &'a Net) -> Json<'a> {
    let mut fields: Vec<(&'a str, Json<'a>)> = vec![
        ("id", Json::String(net.id.as_str())),
        ("kind", Json::String(net.kind.as_str())),
    ];
    if let Some(voltage) = net.voltage {
        fields.push(("voltage", quantity_json(voltage.value, Voltage::UNIT)));
    }
    Json::Object(fields)
}

fn probe_json<'a>(probe: &'a Probe) -> Json<'a> {
    let mut fields: Vec<(&'a str, Json<'a>)> = vec![
        ("id", Json::String(probe.id().as_str())),
        ("kind", Json::String(probe.kind().as_str())),
    ];
    match probe {
        Probe::NetVoltage { net, .. } => fields.push(("net", Json::String(net.as_str()))),
        Probe::GpioLevel { component, .. } | Probe::Current { component, .. } => {
            fields.push(("component", Json::String(component.as_str())));
        }
    }
    fields.push(("unit", Json::String(probe.unit())));
    Json::Object(fields)
}

fn push_indent(output: &mut String, indent: usize) {
    for _ in 0..indent {
        output.push_str("  ");
    }
}

fn write_json(json: &Json<'_>, indent: usize, output: &mut String) -> Result<(), CanonicalError> {
    match json {
        Json::Bool(value) => output.push_str(if *value { "true" } else { "false" }),
        Json::Number(value) => {
            if !value.is_finite() {
                return Err(CanonicalError::non_finite());
            }
            output.push_str(&format_finite_number(*value));
        }
        Json::String(value) => write_string(value, output),
        Json::Array(items) => {
            if items.is_empty() {
                output.push_str("[]");
                return Ok(());
            }
            output.push_str("[\n");
            for (index, item) in items.iter().enumerate() {
                push_indent(output, indent + 1);
                write_json(item, indent + 1, output)?;
                if index + 1 < items.len() {
                    output.push(',');
                }
                output.push('\n');
            }
            push_indent(output, indent);
            output.push(']');
        }
        Json::Object(entries) => {
            if entries.is_empty() {
                output.push_str("{}");
                return Ok(());
            }
            output.push_str("{\n");
            for (index, (key, value)) in entries.iter().enumerate() {
                push_indent(output, indent + 1);
                write_string(key, output);
                output.push_str(": ");
                write_json(value, indent + 1, output)?;
                if index + 1 < entries.len() {
                    output.push(',');
                }
                output.push('\n');
            }
            push_indent(output, indent);
            output.push('}');
        }
    }
    Ok(())
}

fn write_string(value: &str, output: &mut String) {
    output.push('"');
    for character in value.chars() {
        match character {
            '"' => output.push_str("\\\""),
            '\\' => output.push_str("\\\\"),
            '\u{08}' => output.push_str("\\b"),
            '\u{0c}' => output.push_str("\\f"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            character if (character as u32) < 0x20 => {
                output.push_str(&format!("\\u{:04x}", character as u32));
            }
            character => output.push(character),
        }
    }
    output.push('"');
}

/// Formats a finite `f64` like ECMAScript `Number::toString` (radix 10),
/// which is the format `JSON.stringify` emits. Non-finite values render as
/// `null` defensively; the canonical writer rejects them before calling.
pub(crate) fn format_finite_number(value: f64) -> String {
    if !value.is_finite() {
        return "null".to_owned();
    }
    if value == 0.0 {
        return "0".to_owned();
    }

    let negative = value < 0.0;
    let absolute = value.abs();
    // Rust's LowerExp yields the shortest round-tripping scientific form,
    // for example `1.2345e2` or `1e-7`.
    let scientific = format!("{absolute:e}");
    let (mantissa, exponent) = scientific
        .split_once('e')
        .expect("LowerExp output always contains an exponent separator");
    let exponent: i32 = exponent
        .parse()
        .expect("LowerExp output always has an integer exponent");
    let digits: String = mantissa
        .chars()
        .filter(|character| *character != '.')
        .collect();
    let digit_count = digits.len() as i32;
    let decimal_point = exponent + 1;

    let mut output = String::new();
    if negative {
        output.push('-');
    }
    if digit_count <= decimal_point && decimal_point <= 21 {
        output.push_str(&digits);
        for _ in 0..(decimal_point - digit_count) {
            output.push('0');
        }
    } else if 0 < decimal_point && decimal_point <= 21 {
        let split = decimal_point as usize;
        output.push_str(&digits[..split]);
        output.push('.');
        output.push_str(&digits[split..]);
    } else if -6 < decimal_point && decimal_point <= 0 {
        output.push_str("0.");
        for _ in 0..(-decimal_point) {
            output.push('0');
        }
        output.push_str(&digits);
    } else {
        output.push_str(&digits[..1]);
        if digit_count > 1 {
            output.push('.');
            output.push_str(&digits[1..]);
        }
        output.push('e');
        if decimal_point > 0 {
            output.push('+');
        } else {
            output.push('-');
        }
        output.push_str(&(decimal_point - 1).abs().to_string());
    }
    output
}

#[cfg(test)]
mod tests {
    use super::format_finite_number;

    #[test]
    fn formats_numbers_like_javascript() {
        let cases: [(f64, &str); 20] = [
            (0.0, "0"),
            (-0.0, "0"),
            (1.0, "1"),
            (10000.0, "10000"),
            (1e-7, "1e-7"),
            (2e-11, "2e-11"),
            (1e-10, "1e-10"),
            (0.1, "0.1"),
            (0.000001, "0.000001"),
            (123.45, "123.45"),
            (1e20, "100000000000000000000"),
            (1e21, "1e+21"),
            (1.5e-7, "1.5e-7"),
            (-2.5, "-2.5"),
            (84_000_000.0, "84000000"),
            (1e-6, "0.000001"),
            (9.999999e-7, "9.999999e-7"),
            (1.23e-5, "0.0000123"),
            (1e16, "10000000000000000"),
            (1e17, "100000000000000000"),
        ];
        for (value, expected) in cases {
            assert_eq!(format_finite_number(value), expected, "value {value}");
        }
    }
}
