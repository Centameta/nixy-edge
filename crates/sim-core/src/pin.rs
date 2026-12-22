//! Digital pin drive states, logic-threshold readback, and the pin driver trait.
//!
//! The boundary is intentionally narrow so a CPU emulator, a scripted test, or
//! a WASM facade can drive MCU pads without sharing any solver internals.
//! Component identifiers passed to [`PinDriver`] are `mcu_gpio` component ids
//! from the loaded Circuit Netlist 1.0 (for example `GPIO_PA5`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Default logic supply voltage for an MCU pad without an explicit
/// `logic_voltage` in the netlist.
pub const DEFAULT_LOGIC_VOLTAGE_V: f64 = 3.3;

/// Default logic threshold in volts, half of [`DEFAULT_LOGIC_VOLTAGE_V`].
pub const DEFAULT_LOGIC_THRESHOLD_V: f64 = DEFAULT_LOGIC_VOLTAGE_V / 2.0;

/// Drive state of a digital/MCU pin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriveState {
    /// High impedance: the pad does not source or sink current.
    HiZ,
    /// Pad is driven to its logic supply voltage through the pin drive
    /// resistance.
    DriveHigh,
    /// Pad is driven to ground through the pin drive resistance.
    DriveLow,
}

impl DriveState {
    /// Returns the stable schema string (`hiz`, `drive_high`, `drive_low`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HiZ => "hiz",
            Self::DriveHigh => "drive_high",
            Self::DriveLow => "drive_low",
        }
    }
}

/// Digital logic level read back by comparing a pin voltage with a threshold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogicLevel {
    /// Voltage at or below the logic threshold.
    Low,
    /// Voltage strictly above the logic threshold.
    High,
}

impl LogicLevel {
    /// Returns the stable schema string (`low`, `high`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::High => "high",
        }
    }

    /// Classifies `voltage_v` against `threshold_v` (strictly greater is high).
    pub fn from_voltage(voltage_v: f64, threshold_v: f64) -> Self {
        if voltage_v > threshold_v {
            Self::High
        } else {
            Self::Low
        }
    }
}

/// Trait implemented by a digital/MCU pin driver such as a CPU emulator.
///
/// The engine never depends on a specific CPU model: it reads the drive state
/// and logic threshold of each `mcu_gpio` component when the caller applies a
/// driver with [`crate::Engine::apply_pin_driver`].
pub trait PinDriver {
    /// Returns the current drive state of the given `mcu_gpio` component id.
    fn drive_state(&self, component: &str) -> DriveState;

    /// Returns the logic threshold in volts used for readback of the given
    /// `mcu_gpio` component id. Defaults to [`DEFAULT_LOGIC_THRESHOLD_V`].
    fn logic_threshold_v(&self, _component: &str) -> f64 {
        DEFAULT_LOGIC_THRESHOLD_V
    }
}

/// Engine-side state of one `mcu_gpio` pad.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinState {
    /// Current drive state of the pad.
    pub drive: DriveState,
    /// Logic supply voltage in volts used for `DriveHigh`.
    pub logic_voltage_v: f64,
    /// Logic threshold in volts used for readback.
    pub threshold_v: f64,
}

impl PinState {
    /// Creates the default HiZ state for a pad with the given logic supply.
    pub(crate) fn new(logic_voltage_v: f64) -> Self {
        Self {
            drive: DriveState::HiZ,
            logic_voltage_v,
            threshold_v: logic_voltage_v / 2.0,
        }
    }
}

/// Result of reading an MCU GPIO pad back as a logic level.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PinReading {
    /// Logic level derived from `voltage_v` and `threshold_v`.
    pub logic: LogicLevel,
    /// Pad net voltage in volts.
    pub voltage_v: f64,
    /// Logic threshold in volts that was applied.
    pub threshold_v: f64,
}

/// Simple in-memory [`PinDriver`] useful for tests and scripted front ends.
///
/// Unset pads default to [`DriveState::HiZ`] and unset thresholds default to
/// [`DEFAULT_LOGIC_THRESHOLD_V`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PinBank {
    drives: BTreeMap<String, DriveState>,
    thresholds: BTreeMap<String, f64>,
}

impl PinBank {
    /// Creates an empty pin bank.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the drive state of one `mcu_gpio` component id.
    pub fn set_drive(&mut self, component: impl Into<String>, state: DriveState) {
        self.drives.insert(component.into(), state);
    }

    /// Sets the logic threshold of one `mcu_gpio` component id.
    pub fn set_threshold(&mut self, component: impl Into<String>, threshold_v: f64) {
        self.thresholds.insert(component.into(), threshold_v);
    }
}

impl PinDriver for PinBank {
    fn drive_state(&self, component: &str) -> DriveState {
        self.drives
            .get(component)
            .copied()
            .unwrap_or(DriveState::HiZ)
    }

    fn logic_threshold_v(&self, component: &str) -> f64 {
        self.thresholds
            .get(component)
            .copied()
            .unwrap_or(DEFAULT_LOGIC_THRESHOLD_V)
    }
}

#[cfg(test)]
mod tests {
    use super::{DriveState, LogicLevel, PinBank, PinDriver};

    #[test]
    fn classifies_logic_levels_against_threshold() {
        assert_eq!(LogicLevel::from_voltage(0.0, 1.65), LogicLevel::Low);
        assert_eq!(LogicLevel::from_voltage(1.65, 1.65), LogicLevel::Low);
        assert_eq!(LogicLevel::from_voltage(1.66, 1.65), LogicLevel::High);
    }

    #[test]
    fn pin_bank_defaults_to_high_impedance_and_default_threshold() {
        let mut bank = PinBank::new();
        assert_eq!(bank.drive_state("GPIO_PA5"), DriveState::HiZ);
        assert_eq!(bank.logic_threshold_v("GPIO_PA5"), 1.65);

        bank.set_drive("GPIO_PA5", DriveState::DriveHigh);
        bank.set_threshold("GPIO_PA5", 2.0);
        assert_eq!(bank.drive_state("GPIO_PA5"), DriveState::DriveHigh);
        assert_eq!(bank.logic_threshold_v("GPIO_PA5"), 2.0);
    }
}
