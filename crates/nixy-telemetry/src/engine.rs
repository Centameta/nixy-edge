//! Engine and fuel telemetry data.

use serde::{Deserialize, Serialize};

/// Engine operating data decoded from J1939 PGNs.
///
/// Covers the key metrics tracked by Sibros, Geotab, and Samsara:
/// RPM, torque, temperatures, and fault information.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineData {
    /// Engine speed in revolutions per minute (SPN 190 / PGN EEC1).
    pub speed_rpm: f32,
    /// Actual engine torque as a percentage of reference torque (SPN 513 / PGN EEC1).
    pub torque_pct: f32,
    /// Engine coolant temperature in °C (SPN 110 / PGN ET1).
    pub coolant_temp_c: f32,
    /// Engine oil temperature in °C (SPN 175 / PGN ET1).
    pub oil_temp_c: f32,
    /// Engine oil pressure in kPa (SPN 100 / PGN EOP).
    pub oil_pressure_kpa: f32,
    /// Intake manifold air temperature in °C (SPN 105 / PGN IT1).
    pub intake_air_temp_c: f32,
    /// Turbocharger boost pressure in kPa (SPN 102 / PGN EBC2).
    pub boost_pressure_kpa: f32,
    /// Throttle / accelerator pedal position, 0–100 % (SPN 91 / PGN EEC2).
    pub throttle_pct: f32,
    /// Number of active Diagnostic Trouble Codes (PGN DM1).
    pub active_dtc_count: u8,
    /// Total engine operating hours (SPN 247 / PGN HOURS).
    pub engine_hours: f32,
    /// UTC timestamp of this sample.
    pub timestamp: nixy_common::Timestamp,
}

impl EngineData {
    /// Returns `true` when the coolant temperature is in the safe operating range.
    ///
    /// Normal range: −40 °C to +107 °C per SAE J1939-71 §5.3.38.
    #[must_use]
    pub fn coolant_in_range(&self) -> bool {
        self.coolant_temp_c >= -40.0 && self.coolant_temp_c <= 107.0
    }

    /// Returns `true` when the engine speed is within the normal operating range.
    ///
    /// Upper bound of 4 000 RPM used as a reasonable safety limit for most
    /// heavy-duty engines; actual limits are engine-specific.
    #[must_use]
    pub fn speed_in_range(&self) -> bool {
        self.speed_rpm >= 0.0 && self.speed_rpm <= 4_000.0
    }
}

/// Fuel telemetry data.
///
/// Models the fuel economy metrics provided by Geotab, Motive, and Sibros.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FuelData {
    /// Fuel tank level as a percentage (0 = empty, 100 = full).
    pub level_pct: f32,
    /// Instantaneous fuel consumption rate in litres per hour (SPN 183 / PGN LFE).
    pub rate_lph: f32,
    /// Instantaneous fuel economy in km/L (derived from speed and rate).
    pub economy_kml: f32,
    /// Total fuel consumed over the lifetime of the engine in litres (SPN 250 / PGN LFE).
    pub total_consumed_l: f32,
    /// UTC timestamp of this sample.
    pub timestamp: nixy_common::Timestamp,
}

impl FuelData {
    /// Compute instantaneous fuel economy from speed and rate.
    ///
    /// Returns `None` when the fuel rate is zero (prevents division by zero).
    #[must_use]
    pub fn compute_economy_kml(speed_kmh: f32, rate_lph: f32) -> Option<f32> {
        if rate_lph <= 0.0 {
            None
        } else {
            Some(speed_kmh / rate_lph)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn sample_engine() -> EngineData {
        EngineData {
            speed_rpm: 1_500.0,
            torque_pct: 60.0,
            coolant_temp_c: 85.0,
            oil_temp_c: 90.0,
            oil_pressure_kpa: 350.0,
            intake_air_temp_c: 35.0,
            boost_pressure_kpa: 180.0,
            throttle_pct: 40.0,
            active_dtc_count: 0,
            engine_hours: 1_234.5,
            timestamp: Utc::now(),
        }
    }

    #[test]
    fn coolant_normal_range() {
        let e = sample_engine();
        assert!(e.coolant_in_range());
    }

    #[test]
    fn coolant_overheat() {
        let mut e = sample_engine();
        e.coolant_temp_c = 115.0;
        assert!(!e.coolant_in_range());
    }

    #[test]
    fn speed_in_range() {
        let e = sample_engine();
        assert!(e.speed_in_range());
    }

    #[test]
    fn fuel_economy() {
        let eco = FuelData::compute_economy_kml(80.0, 20.0);
        assert_eq!(eco, Some(4.0));
    }

    #[test]
    fn fuel_economy_zero_rate() {
        assert!(FuelData::compute_economy_kml(80.0, 0.0).is_none());
    }
}
