//! Builds the firmware that a device description selects.

use std::{
    error::Error,
    path::{Path, PathBuf},
    process::Command,
};

use device_description::{Device, FirmwareSupport};

/// Tells the firmware build script which device description to compile in.
const DEVICE_ENV: &str = "NIXY_DEVICE";

/// How to compile firmware.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    Release,
    /// For a debugger: variables hold what the source says at every line.
    Debuggable,
}

impl Profile {
    /// The Cargo profile, which also names its output directory.
    const fn name(self) -> &'static str {
        match self {
            Self::Release => "release",
            Self::Debuggable => "firmware-debug",
        }
    }
}

/// A device description whose chip, wiring and firmware crate are supported.
pub struct DeviceFirmware {
    pub device: Device,
    support: &'static FirmwareSupport,
    description: PathBuf,
}

impl DeviceFirmware {
    /// Path of the ELF that [`build`] writes.
    pub fn elf(&self, root: &Path, profile: Profile) -> PathBuf {
        root.join("target")
            .join(self.support.rust_target)
            .join(profile.name())
            .join(&self.device.firmware.package)
    }
}

/// Load the description at `path` and check it against the repository.
pub fn load(root: &Path, path: &Path) -> Result<DeviceFirmware, Box<dyn Error>> {
    let description = path
        .canonicalize()
        .map_err(|error| format!("{}: {error}", path.display()))?;
    let device = Device::read(&description)?;
    let named = |error: Box<dyn Error>| format!("{}: {error}", path.display());
    let support = device
        .firmware_support(root)
        .map_err(|error| named(error.into()))?;
    check_features(root, &device).map_err(named)?;
    Ok(DeviceFirmware {
        device,
        support,
        description,
    })
}

/// Build the firmware for `firmware` and return the ELF path.
pub fn build(
    root: &Path,
    firmware: &DeviceFirmware,
    profile: Profile,
) -> Result<PathBuf, Box<dyn Error>> {
    let selected = &firmware.device.firmware;
    crate::run(
        Command::new(env!("CARGO"))
            .current_dir(root)
            .env(DEVICE_ENV, &firmware.description)
            .args(["build", "--locked", "-p", &selected.package])
            .args(["--profile", profile.name()])
            .args(["--features", &selected.features.join(",")])
            .args(["--target", firmware.support.rust_target])
            .arg("--target-dir")
            .arg(root.join("target")),
    )?;
    Ok(firmware.elf(root, profile))
}

fn check_features(root: &Path, device: &Device) -> Result<(), Box<dyn Error>> {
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
    let name = &device.firmware.package;
    let package = metadata["packages"]
        .as_array()
        .and_then(|packages| {
            packages
                .iter()
                .find(|package| package["name"] == name.as_str())
        })
        .ok_or_else(|| format!("firmware.crate: {name:?} is not a workspace member"))?;
    for feature in &device.firmware.features {
        if package["features"].get(feature).is_none() {
            return Err(format!("firmware.features: {name:?} has no feature {feature:?}").into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_firmware_feature_is_named() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("xtask sits in the repository root");
        let mut device = Device::read(&root.join(crate::REFERENCE_DEVICE)).expect("valid device");
        check_features(root, &device).expect("reference features exist");
        device.firmware.features = vec!["turbo".into()];
        let error = check_features(root, &device)
            .expect_err("unknown feature must be rejected")
            .to_string();
        assert!(error.contains("firmware.features"), "{error}");
    }
}
