//! Maintenance scheduling, work orders, and inspection records.
//!
//! Implements the preventive maintenance and inspection features core to
//! **Fleetio** and supported by **Geotab** and **Samsara**.

use chrono::Utc;
use serde::{Deserialize, Serialize};

use nixy_common::{Timestamp, VehicleId};

/// Basis for a maintenance interval – kilometres or engine-hours.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum MaintenanceInterval {
    /// Trigger maintenance every N kilometres.
    Kilometres(f64),
    /// Trigger maintenance every N engine hours.
    EngineHours(f32),
    /// Trigger maintenance on a fixed calendar schedule (days between services).
    Calendar {
        /// Days between services.
        days: u32,
    },
}

/// A scheduled maintenance task.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MaintenanceSchedule {
    /// Unique identifier.
    pub id: uuid::Uuid,
    /// Vehicle this schedule belongs to.
    pub vehicle_id: VehicleId,
    /// Short name of the service (e.g., `"Oil Change"`).
    pub name: String,
    /// Full description.
    pub description: String,
    /// How often the service is due.
    pub interval: MaintenanceInterval,
    /// Odometer reading at the last service.
    pub last_service_odometer_km: f64,
    /// Engine hours at the last service (used when interval is `EngineHours`).
    pub last_service_engine_hours: f32,
    /// Date/time of the last service.
    pub last_service_date: Option<Timestamp>,
}

impl MaintenanceSchedule {
    /// Create a new maintenance schedule.
    pub fn new(
        vehicle_id: VehicleId,
        name: impl Into<String>,
        description: impl Into<String>,
        interval: MaintenanceInterval,
    ) -> Self {
        Self {
            id: uuid::Uuid::new_v4(),
            vehicle_id,
            name: name.into(),
            description: description.into(),
            interval,
            last_service_odometer_km: 0.0,
            last_service_engine_hours: 0.0,
            last_service_date: None,
        }
    }

    /// Returns `true` when maintenance is due given current odometer / hours.
    #[must_use]
    pub fn is_due(&self, current_odometer_km: f64, current_hours: f32) -> bool {
        match &self.interval {
            MaintenanceInterval::Kilometres(km) => {
                current_odometer_km - self.last_service_odometer_km >= *km
            }
            MaintenanceInterval::EngineHours(h) => {
                // Compare hours elapsed since last service against the interval.
                current_hours - self.last_service_engine_hours >= *h
            }
            MaintenanceInterval::Calendar { days } => {
                match self.last_service_date {
                    None => true,
                    Some(last) => {
                        let elapsed = Utc::now().signed_duration_since(last);
                        elapsed.num_days() >= (*days as i64)
                    }
                }
            }
        }
    }
}

/// A completed maintenance work order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MaintenanceRecord {
    /// Unique identifier.
    pub id: uuid::Uuid,
    /// Vehicle serviced.
    pub vehicle_id: VehicleId,
    /// Which schedule this record fulfils (if any).
    pub schedule_id: Option<uuid::Uuid>,
    /// Description of work performed.
    pub work_performed: String,
    /// Parts replaced (part name → quantity).
    pub parts: Vec<PartUsage>,
    /// Labour hours.
    pub labour_hours: f32,
    /// Total cost in the fleet's currency (minor units, e.g. USD cents).
    pub total_cost_cents: u64,
    /// Odometer at time of service.
    pub odometer_km: f64,
    /// Engine hours at time of service.
    pub engine_hours: f32,
    /// Service completion date.
    pub completed_at: Timestamp,
    /// Technician name or ID.
    pub technician: String,
}

/// A part used in a maintenance work order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PartUsage {
    /// Part number.
    pub part_number: String,
    /// Human-readable name.
    pub name: String,
    /// Quantity used.
    pub quantity: u32,
    /// Unit cost in minor currency units.
    pub unit_cost_cents: u64,
}

/// DVIR (Driver Vehicle Inspection Report) – pre-trip / post-trip inspection.
///
/// Mirrors the inspection forms required by FMCSA 49 CFR § 396.11 and
/// supported by all major fleet platforms.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InspectionReport {
    /// Unique identifier.
    pub id: uuid::Uuid,
    /// Vehicle inspected.
    pub vehicle_id: VehicleId,
    /// Inspector (driver or technician) ID.
    pub inspector: String,
    /// Whether any defects were found.
    pub defects_found: bool,
    /// List of identified defects.
    pub defects: Vec<String>,
    /// Whether the vehicle is safe to operate.
    pub safe_to_operate: bool,
    /// Type of inspection.
    pub inspection_type: InspectionType,
    /// Odometer reading at inspection.
    pub odometer_km: f64,
    /// When the inspection was completed.
    pub completed_at: Timestamp,
    /// Optional notes.
    pub notes: String,
}

/// DVIR inspection type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InspectionType {
    /// Pre-trip inspection before starting a journey.
    PreTrip,
    /// Post-trip inspection at the end of a journey.
    PostTrip,
    /// Unscheduled interim inspection.
    Interim,
}

impl InspectionReport {
    /// Create a new inspection report.
    pub fn new(
        vehicle_id: VehicleId,
        inspector: impl Into<String>,
        inspection_type: InspectionType,
        odometer_km: f64,
    ) -> Self {
        Self {
            id: uuid::Uuid::new_v4(),
            vehicle_id,
            inspector: inspector.into(),
            defects_found: false,
            defects: Vec::new(),
            safe_to_operate: true,
            inspection_type,
            odometer_km,
            completed_at: Utc::now(),
            notes: String::new(),
        }
    }

    /// Add a defect to the report (automatically marks `defects_found = true`).
    pub fn add_defect(&mut self, defect: impl Into<String>) {
        self.defects.push(defect.into());
        self.defects_found = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nixy_common::VehicleId;

    #[test]
    fn maintenance_due_by_km() {
        let vehicle_id = VehicleId::new();
        let mut sched = MaintenanceSchedule::new(
            vehicle_id,
            "Oil Change",
            "5W-30 synthetic oil change",
            MaintenanceInterval::Kilometres(10_000.0),
        );
        sched.last_service_odometer_km = 50_000.0;
        assert!(!sched.is_due(55_000.0, 0.0)); // 5 000 km – not yet due
        assert!(sched.is_due(60_000.0, 0.0)); // exactly due
        assert!(sched.is_due(62_000.0, 0.0)); // overdue
    }

    #[test]
    fn maintenance_due_by_engine_hours() {
        let vehicle_id = VehicleId::new();
        let mut sched = MaintenanceSchedule::new(
            vehicle_id,
            "Filter Change",
            "Air filter replacement",
            MaintenanceInterval::EngineHours(500.0),
        );
        sched.last_service_engine_hours = 1_000.0;
        assert!(!sched.is_due(0.0, 1_400.0)); // 400 h elapsed – not yet due
        assert!(sched.is_due(0.0, 1_500.0)); // exactly due
        assert!(sched.is_due(0.0, 1_600.0)); // overdue
    }

    #[test]
    fn inspection_defect_tracking() {
        let vehicle_id = VehicleId::new();
        let mut report = InspectionReport::new(
            vehicle_id,
            "Driver001",
            InspectionType::PreTrip,
            75_000.0,
        );
        assert!(!report.defects_found);

        report.add_defect("Left headlight inoperative");
        assert!(report.defects_found);
        assert_eq!(report.defects.len(), 1);
    }
}
