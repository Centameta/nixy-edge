//! Fleet alert management.
//!
//! Provides the rule-based alerting engine used by Geotab's exception rules,
//! Samsara's alerts, and Motive's notification system.

use chrono::Utc;
use serde::{Deserialize, Serialize};

use nixy_common::{Timestamp, VehicleId};

/// Severity of a fleet alert.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertSeverity {
    /// Informational – no immediate action required.
    Info,
    /// Warning – should be reviewed soon.
    Warning,
    /// Critical – requires immediate attention.
    Critical,
}

impl std::fmt::Display for AlertSeverity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Info => write!(f, "INFO"),
            Self::Warning => write!(f, "WARNING"),
            Self::Critical => write!(f, "CRITICAL"),
        }
    }
}

/// Category of a fleet alert.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertKind {
    /// Vehicle exceeded configured speed limit.
    Speeding {
        /// Measured speed in km/h.
        speed_kmh: u32,
        /// Limit that was exceeded.
        limit_kmh: u32,
    },
    /// Vehicle entered or exited a geofence zone.
    Geofence {
        /// Zone name.
        zone: String,
        /// `true` = entered, `false` = exited.
        entered: bool,
    },
    /// Active DTC detected on the vehicle's CAN bus.
    ActiveDtc {
        /// J1939 SPN.
        spn: u32,
        /// Failure Mode Indicator.
        fmi: u8,
        /// Description.
        description: String,
    },
    /// Preventive maintenance is due or overdue.
    MaintenanceDue {
        /// Name of the maintenance task.
        task: String,
        /// `true` = overdue; `false` = due soon.
        overdue: bool,
    },
    /// Battery / voltage below operating threshold.
    LowBattery {
        /// Battery voltage.
        voltage_v: f32,
    },
    /// Fuel level below configured threshold.
    LowFuel {
        /// Tank level percentage.
        level_pct: f32,
    },
    /// Driver HOS violation detected.
    HosViolation {
        /// Description of the violation.
        detail: String,
    },
    /// Vehicle safety monitor entered safe state.
    SafetyEvent {
        /// Summary of the safety event.
        detail: String,
    },
    /// Loss of GNSS fix for longer than the configured threshold.
    GnssLost,
    /// Telemetry link (MQTT) lost.
    TelemetryLinkLost,
}

/// A fleet alert record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Alert {
    /// Unique identifier.
    pub id: uuid::Uuid,
    /// Vehicle this alert relates to.
    pub vehicle_id: VehicleId,
    /// Alert severity.
    pub severity: AlertSeverity,
    /// Alert category and payload.
    pub kind: AlertKind,
    /// Human-readable message.
    pub message: String,
    /// GPS latitude where the alert was triggered (if applicable).
    pub latitude: Option<f64>,
    /// GPS longitude where the alert was triggered.
    pub longitude: Option<f64>,
    /// When the alert was raised.
    pub raised_at: Timestamp,
    /// When the alert was acknowledged (`None` = not yet acknowledged).
    pub acknowledged_at: Option<Timestamp>,
}

impl Alert {
    /// Create a new alert.
    pub fn new(
        vehicle_id: VehicleId,
        severity: AlertSeverity,
        kind: AlertKind,
        message: impl Into<String>,
    ) -> Self {
        Self {
            id: uuid::Uuid::new_v4(),
            vehicle_id,
            severity,
            kind,
            message: message.into(),
            latitude: None,
            longitude: None,
            raised_at: Utc::now(),
            acknowledged_at: None,
        }
    }

    /// Mark the alert as acknowledged.
    pub fn acknowledge(&mut self) {
        self.acknowledged_at = Some(Utc::now());
    }

    /// Returns `true` when the alert has been acknowledged.
    #[must_use]
    pub fn is_acknowledged(&self) -> bool {
        self.acknowledged_at.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nixy_common::VehicleId;

    #[test]
    fn alert_acknowledge() {
        let vid = VehicleId::new();
        let mut alert = Alert::new(
            vid,
            AlertSeverity::Warning,
            AlertKind::LowFuel { level_pct: 8.0 },
            "Fuel level below 10%",
        );
        assert!(!alert.is_acknowledged());
        alert.acknowledge();
        assert!(alert.is_acknowledged());
    }

    #[test]
    fn severity_ordering() {
        assert!(AlertSeverity::Info < AlertSeverity::Warning);
        assert!(AlertSeverity::Warning < AlertSeverity::Critical);
    }
}
