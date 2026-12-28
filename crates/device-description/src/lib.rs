//! Parses and validates device descriptions (`devices/<name>/device.yaml`).
//!
//! [`Device::read`] checks a description on its own. [`Device::firmware_support`]
//! also checks that the firmware can run on the described chip and wiring.

use std::{
    error::Error,
    fmt, fs,
    num::NonZeroU32,
    path::{Component, Path},
};

use serde::Deserialize;
use wire_protocol::NodeId;

const SCHEMA_VERSION: u32 = 0;
const NODE_ID_HEX_LEN: usize = 32;
/// Telemetry carries temperature as an `i16` in hundredths of a degree.
const WIRE_LIMIT_C: f64 = i16::MAX as f64 / 100.0;

/// Chips that `firmware/stm32-node` supports, with the board wiring compiled into it.
const SUPPORT: &[FirmwareSupport] = &[FirmwareSupport {
    package: "stm32-node",
    chip: "stm32f103rb",
    rust_target: "thumbv7m-none-eabi",
    core_hz: 8_000_000,
    sensor_bus: "i2c1",
    sensor_i2c_address: 0x77,
    uart: "uart2",
    baud: 115_200,
    tx_pin: "PA2",
    rx_pin: "PA3",
}];

/// A chip that a firmware crate runs on, and the wiring it expects there.
#[derive(Debug)]
pub struct FirmwareSupport {
    package: &'static str,
    chip: &'static str,
    /// Rust target triple the firmware is built for.
    pub rust_target: &'static str,
    /// Core clock the firmware runs at.
    pub core_hz: u32,
    sensor_bus: &'static str,
    sensor_i2c_address: u8,
    uart: &'static str,
    baud: u32,
    tx_pin: &'static str,
    rx_pin: &'static str,
}

/// A nixy-edge device description, format version 0.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Device {
    schema_version: u32,
    /// Device name, also the directory it lives in.
    pub name: String,
    /// Node ID as 32 hex digits; [`Device::node`] decodes it.
    pub node_id: String,
    /// Chip the node runs on.
    pub target: Target,
    /// Firmware the node runs.
    pub firmware: Firmware,
    /// Sensor attached to the node.
    pub sensor: Sensor,
    reporting: Reporting,
    /// Link from the node to the gateway.
    pub field_link: FieldLink,
}

/// Chip selection.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    /// LabWired chip manifest, relative to the repository root.
    pub chip: String,
}

/// Firmware crate selection.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Firmware {
    /// Workspace package that builds the firmware.
    #[serde(rename = "crate")]
    pub package: String,
    /// Cargo features to build it with.
    pub features: Vec<String>,
}

/// Sensor model, wiring and plausible readings.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sensor {
    /// Sensor part.
    pub model: SensorModel,
    /// LabWired peripheral the sensor is attached to.
    pub bus: String,
    /// 7-bit I2C address.
    pub i2c_address: u8,
    quantity: Quantity,
    unit: Unit,
    /// Plausible readings, in the sensor's unit.
    pub valid_range: ValidRange,
}

/// Supported sensor parts. `stm32-node` reads either with the same driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SensorModel {
    /// Bosch BME280: temperature, pressure and humidity.
    Bme280,
    /// Bosch BMP280: temperature and pressure.
    Bmp280,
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

/// Inclusive range of plausible readings.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValidRange {
    min: f64,
    max: f64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reporting {
    interval_ms: NonZeroU32,
}

/// Node-side end of the field link.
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
    /// Read and validate the description at `path`.
    ///
    /// # Errors
    ///
    /// Returns an error naming the offending field, or the file when it cannot
    /// be read.
    pub fn read(path: &Path) -> Result<Self, Box<dyn Error>> {
        let text =
            fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;
        Self::parse(&text).map_err(|error| format!("{}: {error}", path.display()).into())
    }

    /// Parse and validate a description from its YAML text.
    ///
    /// # Errors
    ///
    /// Returns an error naming the offending field.
    pub fn parse(text: &str) -> Result<Self, Box<dyn Error>> {
        let device: Self = serde_yaml::from_str(text)?;
        if device.schema_version != SCHEMA_VERSION {
            return Err(format!(
                "schema_version: expected {SCHEMA_VERSION}, got {}",
                device.schema_version
            )
            .into());
        }
        check_name(&device.name)?;
        check_node_id(&device.node_id)?;
        check_range(&device.sensor.valid_range)?;
        check_peripheral("sensor.bus", &device.sensor.bus)?;
        check_i2c_address(device.sensor.i2c_address)?;
        check_peripheral("field_link.peripheral", &device.field_link.peripheral)?;
        check_pins(&device.field_link)?;
        Ok(device)
    }

    /// Find the firmware support for this device's chip and wiring.
    ///
    /// The chip manifest is read from the repository at `root`.
    ///
    /// # Errors
    ///
    /// Returns an error naming the field that the firmware does not support.
    pub fn firmware_support(&self, root: &Path) -> Result<&'static FirmwareSupport, String> {
        let chip = chip_name(root, &self.target.chip)?;
        let package = &self.firmware.package;
        let supported = || SUPPORT.iter().filter(|entry| entry.package == package);
        if supported().next().is_none() {
            return Err(format!("firmware.crate: {package:?} supports no chip"));
        }
        let support = supported()
            .find(|entry| entry.chip == chip)
            .ok_or_else(|| {
                let chips: Vec<_> = supported().map(|entry| entry.chip).collect();
                format!(
                    "target.chip: {package:?} does not support {chip:?}; supported: {}",
                    chips.join(", ")
                )
            })?;
        support.check_wiring(self)?;
        Ok(support)
    }

    /// Reporting interval in milliseconds, until a configuration changes it.
    pub fn interval_ms(&self) -> NonZeroU32 {
        self.reporting.interval_ms
    }

    /// The node ID as the wire protocol carries it.
    ///
    /// # Errors
    ///
    /// Returns an error when `node_id` was changed to something that is not
    /// hexadecimal after validation.
    pub fn node(&self) -> Result<NodeId, String> {
        u128::from_str_radix(&self.node_id, 16)
            .map(|id| NodeId(id.to_be_bytes()))
            .map_err(|error| format!("node_id: {:?}: {error}", self.node_id))
    }
}

impl Sensor {
    /// Put another part in this one's place, on the same bus.
    ///
    /// The firmware may not support the new wiring;
    /// [`Device::firmware_support`] tells.
    ///
    /// # Errors
    ///
    /// Returns an error when `i2c_address` is not a usable address.
    pub fn swap(&mut self, model: SensorModel, i2c_address: u8) -> Result<(), String> {
        check_i2c_address(i2c_address)?;
        self.model = model;
        self.i2c_address = i2c_address;
        Ok(())
    }
}

impl ValidRange {
    /// Middle of the range.
    pub fn midpoint(&self) -> f64 {
        self.at(0.5)
    }

    /// Point in the range, from 0 for its lowest to 1 for its highest value.
    pub fn at(&self, fraction: f64) -> f64 {
        self.min + (self.max - self.min) * fraction
    }

    /// Lowest and highest reading in hundredths, as telemetry carries them.
    pub fn centi(&self) -> (i16, i16) {
        // `check_range` keeps both ends within an `i16`.
        let centi = |value: f64| (value * 100.0).round() as i16;
        (centi(self.min), centi(self.max))
    }
}

impl FirmwareSupport {
    fn check_wiring(&self, device: &Device) -> Result<(), String> {
        let expect = |field: &str, actual: &str, expected: &str| {
            if actual == expected {
                return Ok(());
            }
            Err(format!(
                "{field}: {:?} on {} is wired for {expected}, got {actual}",
                self.package, self.chip
            ))
        };
        let (sensor, link) = (&device.sensor, &device.field_link);
        expect("sensor.bus", &sensor.bus, self.sensor_bus)?;
        expect(
            "sensor.i2c_address",
            &format!("{:#04x}", sensor.i2c_address),
            &format!("{:#04x}", self.sensor_i2c_address),
        )?;
        expect("field_link.peripheral", &link.peripheral, self.uart)?;
        expect(
            "field_link.baud",
            &link.baud.to_string(),
            &self.baud.to_string(),
        )?;
        expect("field_link.tx_pin", &link.tx_pin, self.tx_pin)?;
        expect("field_link.rx_pin", &link.rx_pin, self.rx_pin)
    }
}

impl SensorModel {
    /// The LabWired external-device type that models this sensor.
    pub fn labwired_type(&self) -> &'static str {
        match self {
            Self::Bme280 => "bme280",
            Self::Bmp280 => "bmp280",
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

/// Name of the LabWired chip that the manifest at `chip` describes.
fn chip_name(root: &Path, chip: &str) -> Result<String, String> {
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
    let text = |key: &str| {
        manifest
            .get(key)
            .and_then(|value| value.as_str())
            .ok_or_else(|| {
                format!("target.chip: {chip:?} is not a LabWired chip manifest: missing {key}")
            })
    };
    text("arch")?;
    text("name").map(str::to_owned)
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

    const VALID: &str = include_str!("../../../devices/stm32-bme280/device.yaml");

    fn root() -> &'static Path {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .expect("crate sits two levels below the repository root")
    }

    fn validate(text: &str) -> Result<Device, Box<dyn Error>> {
        let device = Device::parse(text)?;
        device.firmware_support(root())?;
        Ok(device)
    }

    /// Validate the reference device with `from` replaced by `to`.
    fn error_after(from: &str, to: &str) -> String {
        assert!(
            VALID.contains(from),
            "reference device no longer contains {from:?}"
        );
        validate(&VALID.replace(from, to))
            .expect_err("mutated device must be rejected")
            .to_string()
    }

    fn fixture_error(name: &str) -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/devices")
            .join(name);
        let text = fs::read_to_string(path).expect("fixture is readable");
        validate(&text)
            .expect_err("bad fixture must be rejected")
            .to_string()
    }

    #[test]
    fn reference_device_is_valid() {
        let device = validate(VALID).expect("reference device is valid");
        assert_eq!(device.name, "stm32-bme280");
        assert_eq!(device.interval_ms().get(), 1000);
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
    fn unsupported_chip_error_lists_the_supported_ones() {
        let error = error_after("chips/stm32f103rb.yaml", "chips/stm32f401.yaml");
        assert!(
            error.contains("stm32f401") && error.contains("supported: stm32f103rb"),
            "{error}"
        );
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
            (
                "chips/stm32f103rb.yaml",
                "chips/stm32f401.yaml",
                "target.chip",
            ),
            ("crate: stm32-node", "crate: missing-node", "firmware.crate"),
            ("model: bme280", "model: dht22", "sensor.model"),
            ("bus: i2c1", "bus: I2C 1", "sensor.bus"),
            ("bus: i2c1", "bus: i2c2", "sensor.bus"),
            ("0x77", "0x78", "sensor.i2c_address"),
            ("0x77", "0x76", "sensor.i2c_address"),
            ("uart2", "uart1", "field_link.peripheral"),
            ("baud: 115200", "baud: 9600", "field_link.baud"),
            ("tx_pin: PA2", "tx_pin: PB6", "field_link.tx_pin"),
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
