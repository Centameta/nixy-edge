//! Generates the LabWired system and smoke-test manifests for a device.

use std::{
    error::Error,
    fs,
    num::NonZeroU32,
    path::{Component, Path, PathBuf},
};

use device_description::Device;
use wire_protocol::{
    MAX_UART_LINE_BYTES, Message, NodeId, Reading, RecordId, ReportingConfig, encode_uart_line,
};

use crate::firmware::{DeviceFirmware, Profile};

/// Directory of the chips LabWired bundles and resolves by bare name.
const BUILTIN_CHIPS: &str = "third_party/labwired/configs/chips";
/// The only firmware crate the smoke-test scenario below is written for.
const SMOKE_FIRMWARE: &str = "stm32-node";
/// Sensor temperature from boot, seen by the first frame.
const BOOT_CENTI_C: i16 = 3150;
/// Sensor temperature after the step, seen by the ordered frames.
const STEP_CENTI_C: i16 = 2500;

/// Manifest contents and the file names they are written under.
struct Manifests {
    system_name: String,
    system: String,
    test_name: String,
    test: String,
}

/// Write both manifests for `device` into `out` and return the test script path.
pub fn write(
    root: &Path,
    firmware: &DeviceFirmware,
    out: &Path,
) -> Result<PathBuf, Box<dyn Error>> {
    fs::create_dir_all(out)?;
    let out = out.canonicalize()?;
    let manifests = render(
        root,
        &firmware.device,
        &firmware.elf(root, Profile::Release),
        &out,
    )?;
    fs::write(out.join(&manifests.system_name), manifests.system)?;
    let test = out.join(&manifests.test_name);
    fs::write(&test, manifests.test)?;
    Ok(test)
}

/// Render the manifests as they should read when stored in `out`.
fn render(
    root: &Path,
    device: &Device,
    elf: &Path,
    out: &Path,
) -> Result<Manifests, Box<dyn Error>> {
    let package = &device.firmware.package;
    if package != SMOKE_FIRMWARE {
        return Err(format!(
            "firmware.crate: no smoke-test scenario for {package:?}; supported: {SMOKE_FIRMWARE:?}"
        )
        .into());
    }
    let system_name = format!("{package}.system.yaml");
    Ok(Manifests {
        system: system_manifest(root, device, out)?,
        test: test_manifest(device, elf, out, &system_name)?,
        test_name: format!("{package}.test.yaml"),
        system_name,
    })
}

/// Render the LabWired system manifest as it should read when stored in `out`.
pub fn system_manifest(root: &Path, device: &Device, out: &Path) -> Result<String, Box<dyn Error>> {
    let package = &device.firmware.package;
    let chip = chip_spec(root, &device.target.chip, out)?;
    let uart = &device.field_link.peripheral;
    let model = device.sensor.model.labwired_type();
    let bus = &device.sensor.bus;
    let address = device.sensor.i2c_address;
    Ok(format!(
        "name: nixy-edge-{package}
chip: {chip}
debug_uart: {uart}
external_devices:
  - id: {model}
    type: {model}
    connection: {bus}
    config:
      i2c_address: {address:#04x}
"
    ))
}

fn test_manifest(
    device: &Device,
    elf: &Path,
    out: &Path,
    system_name: &str,
) -> Result<String, Box<dyn Error>> {
    let node = device.node()?;
    let uart = &device.field_link.peripheral;
    let firmware = yaml_path(&relative(elf, out))?;
    let boot_c = f64::from(BOOT_CENTI_C) / 100.0;
    let step_c = f64::from(STEP_CENTI_C) / 100.0;
    let config = ReportingConfig {
        node,
        revision: NonZeroU32::MIN,
        interval_ms: NonZeroU32::new(10).expect("10 is not zero"),
    };
    let desired = frame(&Message::DesiredConfig(config))?;
    let applied = frame(&Message::AppliedConfig(config))?;
    let first = frame(&telemetry(node, 1, BOOT_CENTI_C))?;
    let mut ordered = String::new();
    for record in 2..=4 {
        let frame = frame(&telemetry(node, record, STEP_CENTI_C))?;
        ordered.push_str(&format!("\n      - \"{frame}\""));
    }
    // The memory assertions check that first boot persisted prefix 1 with
    // magic "NIXY" in slot A of the firmware's boot-prefix flash page.
    Ok(format!(
        "schema_version: \"1.2\"
inputs:
  firmware: {firmware}
  system: {system_name}
limits:
  max_steps: 2000000
  stop_when_assertions_pass: true
  stop_when_assertions_pass_settle_steps: 5000
stimuli:
  - target: {{ channel: temperature }}
    trigger: at_start
    value: {boot_c:?}
  - target: {{ channel: temperature }}
    trigger: !after_cycles {{ cycles: 600000 }}
    value: {step_c:?}
uart_injections:
  - uart: \"{uart}\"
    bytes: \"{desired}\\r\\n\"
    trigger: at_start
assertions:
  - uart_contains: \"{first}\"
  - uart_contains: \"{applied}\"
  - uart_ordered:{ordered}
  - memory_value:
      address: 0x0801FC00
      expected_value: 0x5958494E
      size: 4
  - memory_value:
      address: 0x0801FC08
      expected_value: 1
      size: 4
  - expected_stop_reason: assertions_passed
"
    ))
}

/// A record from a node's first boot, whose record prefix is zero.
fn telemetry(node: NodeId, sequence: u128, temperature_centi_c: i16) -> Message {
    Message::Telemetry(Reading {
        node,
        record: RecordId(sequence.to_be_bytes()),
        temperature_centi_c,
    })
}

/// The field-link line for `message`, without its line ending.
fn frame(message: &Message) -> Result<String, Box<dyn Error>> {
    let mut buffer = [0; MAX_UART_LINE_BYTES];
    let line = encode_uart_line(message, &mut buffer)
        .map_err(|error| format!("cannot encode field-link line: {error}"))?;
    Ok(std::str::from_utf8(line)?.trim_end().to_owned())
}

/// Name a bundled chip directly; point at any other manifest by path.
fn chip_spec(root: &Path, chip: &str, out: &Path) -> Result<String, Box<dyn Error>> {
    let path = Path::new(chip);
    if path.parent() == Some(Path::new(BUILTIN_CHIPS))
        && let Some(name) = path.file_stem().and_then(|name| name.to_str())
    {
        return Ok(name.to_owned());
    }
    yaml_path(&relative(&root.join(path), out))
}

/// Express `path` relative to the directory `from`; both must be absolute.
fn relative(path: &Path, from: &Path) -> PathBuf {
    let shared = path
        .components()
        .zip(from.components())
        .take_while(|(a, b)| a == b)
        .count();
    let up = from.components().skip(shared).map(|_| Component::ParentDir);
    up.chain(path.components().skip(shared)).collect()
}

/// Quote `path` for YAML. JSON strings are valid YAML scalars.
fn yaml_path(path: &Path) -> Result<String, Box<dyn Error>> {
    let path = path
        .to_str()
        .ok_or_else(|| format!("{} is not valid UTF-8", path.display()))?;
    Ok(serde_json::to_string(path)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::firmware;

    fn root() -> &'static Path {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("xtask sits in the repository root")
    }

    fn reference() -> DeviceFirmware {
        firmware::load(root(), &root().join(crate::REFERENCE_DEVICE))
            .expect("reference device is valid")
    }

    fn yaml(text: &str) -> serde_yaml::Value {
        serde_yaml::from_str(text).expect("manifest is valid YAML")
    }

    #[test]
    fn reference_device_reproduces_the_committed_bench_manifests() {
        let bench = root().join("bench");
        let reference = reference();
        let manifests = render(
            root(),
            &reference.device,
            &reference.elf(root(), Profile::Release),
            &bench,
        )
        .expect("reference device renders");
        for (name, generated) in [
            (manifests.system_name, manifests.system),
            (manifests.test_name, manifests.test),
        ] {
            let committed = fs::read_to_string(bench.join(&name)).expect("committed manifest");
            assert_eq!(yaml(&generated), yaml(&committed), "{name}");
        }
    }

    #[test]
    fn node_id_and_peripherals_come_from_the_device() {
        let mut device = reference().device;
        device.node_id = "0A".repeat(16);
        device.field_link.peripheral = "uart1".into();
        device.sensor.i2c_address = 0x76;
        let manifests = render(root(), &device, Path::new("/elf"), &root().join("bench"))
            .expect("device renders");
        assert!(
            manifests
                .test
                .contains(&format!("TELEMETRY 0100{}", "0a".repeat(16)))
        );
        assert!(!manifests.test.contains(&"02".repeat(16)));
        assert_eq!(yaml(&manifests.test)["uart_injections"][0]["uart"], "uart1");
        let system = yaml(&manifests.system);
        assert_eq!(system["debug_uart"], "uart1");
        assert_eq!(system["external_devices"][0]["config"]["i2c_address"], 0x76);
    }

    #[test]
    fn firmware_without_a_scenario_is_rejected() {
        let mut device = reference().device;
        device.firmware.package = "xtask".into();
        let error = render(root(), &device, Path::new("/elf"), root())
            .err()
            .expect("no scenario exists");
        assert!(error.to_string().contains("firmware.crate"), "{error}");
    }

    #[test]
    fn chips_outside_the_bundle_are_referenced_by_path() {
        let spec = chip_spec(
            Path::new("/repo"),
            "devices/x/chip.yaml",
            Path::new("/repo/target/sim"),
        )
        .expect("path is UTF-8");
        assert_eq!(spec, "\"../../devices/x/chip.yaml\"");
    }
}
