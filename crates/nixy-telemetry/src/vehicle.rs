//! Aggregated vehicle state – the top-level telemetry snapshot.

use serde::{Deserialize, Serialize};

use crate::{EngineData, FuelData, GpsData};

/// Complete snapshot of a vehicle's operating state at a point in time.
///
/// Aggregates all sensor streams into a single structure that is serialised
/// to JSON and published on `nixy/{vehicle_id}/telemetry/state`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VehicleState {
    /// Unique vehicle identifier.
    pub vehicle_id: nixy_common::VehicleId,
    /// Current GPS position.
    pub gps: Option<GpsData>,
    /// Engine metrics decoded from J1939 CAN bus.
    pub engine: Option<EngineData>,
    /// Fuel metrics.
    pub fuel: Option<FuelData>,
    /// Odometer reading in kilometres.
    pub odometer_km: f64,
    /// Wheel-based vehicle speed in km/h (from J1939 CCVS PGN).
    pub speed_kmh: f32,
    /// Whether the ignition is currently on.
    pub ignition_on: bool,
    /// UTC timestamp of this snapshot.
    pub timestamp: nixy_common::Timestamp,
}

impl VehicleState {
    /// Returns `true` when the vehicle is moving (speed > 2 km/h).
    #[must_use]
    pub fn is_moving(&self) -> bool {
        self.speed_kmh > 2.0
    }

    /// Returns `true` when any active DTCs are present.
    #[must_use]
    pub fn has_active_dtcs(&self) -> bool {
        self.engine
            .as_ref()
            .map(|e| e.active_dtc_count > 0)
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use nixy_common::VehicleId;

    fn base_state() -> VehicleState {
        VehicleState {
            vehicle_id: VehicleId::new(),
            gps: None,
            engine: None,
            fuel: None,
            odometer_km: 12_500.0,
            speed_kmh: 0.0,
            ignition_on: false,
            timestamp: Utc::now(),
        }
    }

    #[test]
    fn not_moving_when_speed_zero() {
        let s = base_state();
        assert!(!s.is_moving());
    }

    #[test]
    fn moving_when_speed_above_threshold() {
        let mut s = base_state();
        s.speed_kmh = 60.0;
        assert!(s.is_moving());
    }

    #[test]
    fn no_dtcs_without_engine_data() {
        let s = base_state();
        assert!(!s.has_active_dtcs());
    }
}
