//! Links the board memory map into the Cortex-M firmware and compiles in the
//! identity and reporting interval from a device description.
//!
//! `NIXY_DEVICE` selects the description by absolute path; the default is the
//! reference device.

use std::{
    env,
    error::Error,
    fs,
    path::{Path, PathBuf},
};

use device_description::Device;

const DEVICE_ENV: &str = "NIXY_DEVICE";
const REFERENCE_DEVICE: &str = "devices/stm32-bme280/device.yaml";

fn main() -> Result<(), Box<dyn Error>> {
    let target = env::var("TARGET")?;
    if target != "thumbv7m-none-eabi" {
        return Ok(());
    }
    let manifest = env::var("CARGO_MANIFEST_DIR")?;
    println!("cargo::rerun-if-changed=memory.x");
    println!("cargo::rustc-link-search={manifest}");
    println!("cargo::rustc-link-arg-bin=stm32-node=-Tlink.x");

    let root = Path::new(&manifest)
        .ancestors()
        .nth(2)
        .ok_or("firmware crate must sit two levels below the repository root")?;
    println!("cargo::rerun-if-env-changed={DEVICE_ENV}");
    let description =
        env::var_os(DEVICE_ENV).map_or_else(|| root.join(REFERENCE_DEVICE), PathBuf::from);
    println!("cargo::rerun-if-changed={}", description.display());
    let device = Device::read(&description)?;
    let support = device.firmware_support(root)?;
    if support.rust_target != target {
        return Err(format!(
            "target.chip: {} needs {}, not {target}",
            device.target.chip, support.rust_target
        )
        .into());
    }
    let constants = format!(
        "/// Node identity from the device description.
const NODE: NodeId = NodeId({:?});
/// Reporting interval until the first `DesiredConfig` is applied.
const DEFAULT_INTERVAL_MS: u32 = {};
",
        device.node()?.0,
        device.interval_ms()
    );
    fs::write(
        Path::new(&env::var("OUT_DIR")?).join("device.rs"),
        constants,
    )?;
    Ok(())
}
