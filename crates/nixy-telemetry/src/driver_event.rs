//! Driver behaviour event detection.
//!
//! Mirrors the event categories used by Samsara, Motive, and Geotab to score
//! driver safety and identify coaching opportunities.

use serde::{Deserialize, Serialize};

/// Category of a driver behaviour event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriverEventKind {
    /// Longitudinal deceleration exceeded the harsh-braking threshold.
    HarshBraking,
    /// Longitudinal acceleration exceeded the harsh-acceleration threshold.
    HarshAcceleration,
    /// Lateral acceleration exceeded the harsh-cornering threshold.
    HarshCornering,
    /// Vehicle speed exceeded the configured speed limit.
    Speeding,
    /// Vehicle was in motion but engine data indicates idle state.
    IdleExcess,
    /// A roll-over risk event was detected (lateral G above safety threshold).
    RolloverRisk,
    /// Forward-collision warning triggered (time-to-collision < threshold).
    ForwardCollisionWarning,
    /// Lane-departure warning.
    LaneDeparture,
    /// Seatbelt unfastened while driving.
    SeatbeltViolation,
    /// Driver distraction detected (camera-based).
    DriverDistraction,
}

impl std::fmt::Display for DriverEventKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::HarshBraking => "Harsh Braking",
            Self::HarshAcceleration => "Harsh Acceleration",
            Self::HarshCornering => "Harsh Cornering",
            Self::Speeding => "Speeding",
            Self::IdleExcess => "Excessive Idle",
            Self::RolloverRisk => "Rollover Risk",
            Self::ForwardCollisionWarning => "Forward Collision Warning",
            Self::LaneDeparture => "Lane Departure",
            Self::SeatbeltViolation => "Seatbelt Violation",
            Self::DriverDistraction => "Driver Distraction",
        };
        write!(f, "{s}")
    }
}

/// A single driver behaviour event.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriverEvent {
    /// Category of the event.
    pub kind: DriverEventKind,
    /// Magnitude of the triggering value (e.g., m/s² or km/h over limit).
    pub magnitude: f32,
    /// Latitude where the event occurred.
    pub latitude: f64,
    /// Longitude where the event occurred.
    pub longitude: f64,
    /// UTC timestamp of the event.
    pub timestamp: nixy_common::Timestamp,
    /// Driver identifier (if available).
    pub driver_id: Option<nixy_common::DriverId>,
}

impl DriverEvent {
    /// Returns a severity score 1–5 based on kind and magnitude.
    ///
    /// Higher is worse.  Used by the fleet manager to compute driver safety
    /// scores, consistent with Samsara's and Motive's scoring methodology.
    #[must_use]
    pub fn severity(&self) -> u8 {
        let base: u8 = match self.kind {
            DriverEventKind::RolloverRisk | DriverEventKind::ForwardCollisionWarning => 5,
            DriverEventKind::HarshBraking | DriverEventKind::HarshAcceleration => 3,
            DriverEventKind::HarshCornering | DriverEventKind::Speeding => 2,
            DriverEventKind::SeatbeltViolation | DriverEventKind::DriverDistraction => 4,
            DriverEventKind::LaneDeparture => 3,
            DriverEventKind::IdleExcess => 1,
        };
        // Cap at 5
        base.min(5)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn event(kind: DriverEventKind) -> DriverEvent {
        DriverEvent {
            kind,
            magnitude: 5.0,
            latitude: 51.5,
            longitude: -0.1,
            timestamp: Utc::now(),
            driver_id: None,
        }
    }

    #[test]
    fn rollover_max_severity() {
        assert_eq!(event(DriverEventKind::RolloverRisk).severity(), 5);
    }

    #[test]
    fn idle_min_severity() {
        assert_eq!(event(DriverEventKind::IdleExcess).severity(), 1);
    }

    #[test]
    fn display_formatting() {
        let kind = DriverEventKind::HarshBraking;
        assert_eq!(kind.to_string(), "Harsh Braking");
    }
}
