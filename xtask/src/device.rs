//! Parses and validates device descriptions (`devices/<name>/device.yaml`).

use std::{
    error::Error,
    fmt, fs,
    num::NonZeroU32,
    path::{Component, Path},
    process::Command,
};

use serde::Deserialize;
use wire_protocol::NodeId;

const SCHEMA_VERSION: u32 = 0;
const NODE_ID_HEX_LEN: usize = 32;
/// Telemetry carries temperature as an `i16` in hundredths of a degree.
const WIRE_LIMIT_C: f64 = i16::MAX as f64 / 100.0;

/// A nixy-edge device description, format version 0.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Device {
    schema_version: u32,
    name: String,
    pub node_id: String,
    pub target: Target,
    pub firmware: Firmware,
    pub sensor: Sensor,
    reporting: Reporting,
    pub field_link: FieldLink,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    /// LabWired chip manifest, relative to the repository root.
    pub chip: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Firmware {
    #[serde(rename = "crate")]
    pub package: String,
    features: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sensor {
    pub model: SensorModel,
    /// LabWired peripheral the sensor is attached to.
    pub bus: String,
    pub i2c_address: u8,
    quantity: Quantity,
    unit: Unit,
    valid_range: ValidRange,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SensorModel {
    Bme280,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Quantity {
    Temperature,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Unit {
    Celsius,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ValidRange {
    min: f64,
    max: f64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reporting {
    interval_ms: NonZeroU32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FieldLink {
    kind: LinkKind,
    /// LabWired UART peripheral that carries the link.
    pub peripheral: String,
    baud: NonZeroU32,
    tx_pin: String,
    rx_pin: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum LinkKind {
    Uart,
}

impl Device {
    /// The node ID as the wire protocol carries it.
    pub fn node(&self) -> Result<NodeId, String> {
        u128::from_str_radix(&self.node_id, 16)
            .map(|id| NodeId(id.to_be_bytes()))
            .map_err(|error| format!("node_id: {:?}: {error}", self.node_id))
    }
}

impl SensorModel {
    /// The LabWired external-device type that models this sensor.
    pub fn labwired_type(&self) -> &'static str {
        match self {
            Self::Bme280 => "bme280",
        }
    }
}

impl fmt::Display for Device {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ValidRange { min, max } = self.sensor.valid_range;
        writeln!(f, "{} (node {})", self.name, self.node_id)?;
        writeln!(f, "  chip: {}", self.target.chip)?;
        writeln!(
            f,
            "  firmware: {} [{}]",
            self.firmware.package,
            self.firmware.features.join(", ")
        )?;
        writeln!(
            f,
            "  sensor: {:?} on {} at {:#04x}, {:?} {min} to {max} {:?}, every {} ms",
            self.sensor.model,
            self.sensor.bus,
            self.sensor.i2c_address,
            self.sensor.quantity,
            self.sensor.unit,
            self.reporting.interval_ms
        )?;
        let FieldLink {
            kind,
            peripheral,
            baud,
            tx_pin,
            rx_pin,
        } = &self.field_link;
        write!(
            f,
            "  field link: {kind:?} on {peripheral} at {baud} baud, TX {tx_pin}, RX {rx_pin}"
        )
    }
}

/// Load `path` and validate it against the repository at `root`.
///
/// Errors name the offending field.
pub fn load(root: &Path, path: &Path) -> Result<Device, Box<dyn Error>> {
    let text = fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;
    parse(root, &text).map_err(|error| format!("{}: {error}", path.display()).into())
}

fn parse(root: &Path, text: &str) -> Result<Device, Box<dyn Error>> {
    let device: Device = serde_yaml::from_str(text)?;
    if device.schema_version != SCHEMA_VERSION {
        return Err(format!(
            "schema_version: expected {SCHEMA_VERSION}, got {}",
            device.schema_version
        )
        .into());
    }
    check_name(&device.name)?;
    check_node_id(&device.node_id)?;
    check_chip(root, &device.target.chip)?;
    check_firmware(root, &device.firmware)?;
    check_range(&device.sensor.valid_range)?;
    check_peripheral("sensor.bus", &device.sensor.bus)?;
    check_i2c_address(device.sensor.i2c_address)?;
    check_peripheral("field_link.peripheral", &device.field_link.peripheral)?;
    check_pins(&device.field_link)?;
    Ok(device)
}

fn check_name(name: &str) -> Result<(), String> {
    let valid = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
    if name.is_empty() || !name.chars().all(valid) {
        return Err(format!(
            "name: {name:?} must be non-empty and use only a-z, 0-9 and '-'"
        ));
    }
    Ok(())
}

fn check_node_id(node_id: &str) -> Result<(), String> {
    if node_id.len() != NODE_ID_HEX_LEN || !node_id.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!(
            "node_id: {node_id:?} must be 16 bytes written as {NODE_ID_HEX_LEN} hex digits"
        ));
    }
    Ok(())
}

fn check_chip(root: &Path, chip: &str) -> Result<(), String> {
    let inside_repo = Path::new(chip)
        .components()
        .all(|part| matches!(part, Component::Normal(_)));
    if chip.is_empty() || !inside_repo {
        return Err(format!(
            "target.chip: {chip:?} must be a path relative to the repository root"
        ));
    }
    let manifest = fs::read_to_string(root.join(chip))
        .map_err(|error| format!("target.chip: unknown chip manifest {chip:?}: {error}"))?;
    let manifest: serde_yaml::Value = serde_yaml::from_str(&manifest)
        .map_err(|error| format!("target.chip: {chip:?} is not valid YAML: {error}"))?;
    for key in ["name", "arch"] {
        if manifest.get(key).and_then(|value| value.as_str()).is_none() {
            return Err(format!(
                "target.chip: {chip:?} is not a LabWired chip manifest: missing {key}"
            ));
        }
    }
    Ok(())
}

fn check_firmware(root: &Path, firmware: &Firmware) -> Result<(), Box<dyn Error>> {
    let output = Command::new(env!("CARGO"))
        .current_dir(root)
        .args(["metadata", "--locked", "--no-deps", "--format-version", "1"])
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    let metadata: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    let name = &firmware.package;
    let package = metadata["packages"]
        .as_array()
        .and_then(|packages| {
            packages
                .iter()
                .find(|package| package["name"] == name.as_str())
        })
        .ok_or_else(|| format!("firmware.crate: {name:?} is not a workspace member"))?;
    for feature in &firmware.features {
        if package["features"].get(feature).is_none() {
            return Err(format!("firmware.features: {name:?} has no feature {feature:?}").into());
        }
    }
    Ok(())
}

fn check_range(range: &ValidRange) -> Result<(), String> {
    let ValidRange { min, max } = *range;
    for (field, value) in [("min", min), ("max", max)] {
        // Written as a negated `contains` so NaN is rejected too.
        if !(-WIRE_LIMIT_C..=WIRE_LIMIT_C).contains(&value) {
            return Err(format!(
                "sensor.valid_range.{field}: {value} is outside the telemetry range of ±{WIRE_LIMIT_C}"
            ));
        }
    }
    if min >= max {
        return Err(format!(
            "sensor.valid_range.min: {min} must be below sensor.valid_range.max: {max}"
        ));
    }
    Ok(())
}

fn check_peripheral(field: &str, id: &str) -> Result<(), String> {
    let valid = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_';
    if id.is_empty() || !id.chars().all(valid) {
        return Err(format!(
            "{field}: {id:?} must be a LabWired peripheral ID such as \"i2c1\""
        ));
    }
    Ok(())
}

fn check_i2c_address(address: u8) -> Result<(), String> {
    // 7-bit addresses outside this range are reserved by the I2C specification.
    if !(0x08..=0x77).contains(&address) {
        return Err(format!(
            "sensor.i2c_address: {address:#04x} is outside 0x08..=0x77"
        ));
    }
    Ok(())
}

fn check_pins(link: &FieldLink) -> Result<(), String> {
    for (field, pin) in [("tx_pin", &link.tx_pin), ("rx_pin", &link.rx_pin)] {
        if pin.trim().is_empty() {
            return Err(format!("field_link.{field}: must name a pin"));
        }
    }
    if link.tx_pin == link.rx_pin {
        return Err(format!(
            "field_link.rx_pin: {} is already used by field_link.tx_pin",
            link.rx_pin
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID: &str = include_str!("../../devices/stm32-bme280/device.yaml");

    fn root() -> &'static Path {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("xtask sits in the repository root")
    }

    /// Validate the reference device with `from` replaced by `to`.
    fn error_after(from: &str, to: &str) -> String {
        assert!(
            VALID.contains(from),
            "reference device no longer contains {from:?}"
        );
        parse(root(), &VALID.replace(from, to))
            .expect_err("mutated device must be rejected")
            .to_string()
    }

    fn fixture_error(name: &str) -> String {
        let path = root().join("xtask/tests/fixtures/devices").join(name);
        load(root(), &path)
            .expect_err("bad fixture must be rejected")
            .to_string()
    }

    #[test]
    fn reference_device_is_valid() {
        let device = parse(root(), VALID).expect("reference device is valid");
        assert_eq!(device.name, "stm32-bme280");
        assert_eq!(device.reporting.interval_ms.get(), 1000);
    }

    #[test]
    fn bad_fixtures_name_the_field() {
        let chip = fixture_error("unknown-chip.yaml");
        assert!(
            chip.contains("target.chip") && chip.contains("stm32f999"),
            "{chip}"
        );
        let interval = fixture_error("missing-interval.yaml");
        assert!(
            interval.contains("reporting") && interval.contains("interval_ms"),
            "{interval}"
        );
        let range = fixture_error("inverted-range.yaml");
        assert!(range.contains("sensor.valid_range.min"), "{range}");
    }

    #[test]
    fn mutated_fields_are_named() {
        let cases = [
            ("schema_version: 0", "schema_version: 1", "schema_version"),
            ("name: stm32-bme280", "name: STM32 node", "name"),
            ("\"02020202", "\"zz020202", "node_id"),
            ("\"02020202", "\"0202", "node_id"),
            ("chip: third_party", "chip: ../third_party", "target.chip"),
            (
                "chips/stm32f103rb.yaml",
                "systems/nucleo-f103rb-bme280.yaml",
                "target.chip",
            ),
            ("crate: stm32-node", "crate: missing-node", "firmware.crate"),
            ("[firmware]", "[turbo]", "firmware.features"),
            ("model: bme280", "model: dht22", "sensor.model"),
            ("bus: i2c1", "bus: I2C 1", "sensor.bus"),
            ("0x77", "0x78", "sensor.i2c_address"),
            (
                "peripheral: uart2",
                "peripheral: \"\"",
                "field_link.peripheral",
            ),
            ("max: 85.0", "max: 400.0", "sensor.valid_range.max"),
            ("min: -40.0", "min: .nan", "sensor.valid_range.min"),
            (
                "interval_ms: 1000",
                "interval_ms: 0",
                "reporting.interval_ms",
            ),
            ("rx_pin: PA3", "rx_pin: PA2", "field_link.rx_pin"),
            ("kind: uart", "kind: can", "field_link.kind"),
            ("baud: 115200", "baud: 115200\n  parity: even", "parity"),
        ];
        for (from, to, field) in cases {
            let error = error_after(from, to);
            assert!(
                error.contains(field),
                "{to:?} should name {field:?}, got {error:?}"
            );
        }
    }
}
