//! Driver records, HOS tracking, and safety-score computation.
//!
//! Implements the driver-management capabilities offered by Motive (HOS
//! compliance) and Samsara (safety scoring).

use chrono::Utc;
use serde::{Deserialize, Serialize};

use nixy_common::{DriverId, Timestamp};

/// Driver personal record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Driver {
    /// Unique driver identifier.
    pub id: DriverId,
    /// Driver's first name.
    pub first_name: String,
    /// Driver's last name.
    pub last_name: String,
    /// Commercial Driver's License number.
    pub cdl_number: String,
    /// CDL expiry date.
    pub cdl_expiry: chrono::NaiveDate,
    /// Medical certificate expiry date.
    pub medical_expiry: chrono::NaiveDate,
    /// When this record was created.
    pub created_at: Timestamp,
}

impl Driver {
    /// Create a new driver record.
    pub fn new(
        first_name: impl Into<String>,
        last_name: impl Into<String>,
        cdl_number: impl Into<String>,
        cdl_expiry: chrono::NaiveDate,
        medical_expiry: chrono::NaiveDate,
    ) -> Self {
        Self {
            id: DriverId::new(),
            first_name: first_name.into(),
            last_name: last_name.into(),
            cdl_number: cdl_number.into(),
            cdl_expiry,
            medical_expiry,
            created_at: Utc::now(),
        }
    }

    /// Full name (first + last).
    #[must_use]
    pub fn full_name(&self) -> String {
        format!("{} {}", self.first_name, self.last_name)
    }

    /// Returns `true` when the CDL has not expired as of today.
    #[must_use]
    pub fn is_cdl_valid(&self) -> bool {
        self.cdl_expiry >= Utc::now().date_naive()
    }
}

/// Hours-of-Service (HOS) record – ELD compliance (FMCSA / 49 CFR Part 395).
///
/// Tracks driving time to ensure compliance with federal HOS regulations,
/// comparable to Motive's ELD functionality.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HoursOfService {
    /// Driver this record belongs to.
    pub driver_id: DriverId,
    /// Cumulative driving hours in the current 8-day rolling window.
    pub driving_hours_8day: f32,
    /// Driving hours in the current 11-hour driving-time limit window.
    pub driving_hours_current_shift: f32,
    /// Total on-duty time in the current 14-hour window.
    pub on_duty_hours_14h_window: f32,
    /// Whether the driver is currently in a 34-hour restart.
    pub in_restart: bool,
    /// Date/time of the last duty-status change.
    pub last_status_change: Timestamp,
    /// Current duty status.
    pub duty_status: DutyStatus,
}

/// ELD duty status categories (FMCSA 49 CFR § 395.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DutyStatus {
    /// Off duty.
    OffDuty,
    /// Sleeper berth.
    SleeperBerth,
    /// Driving.
    Driving,
    /// On duty, not driving.
    OnDutyNotDriving,
}

impl std::fmt::Display for DutyStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OffDuty => write!(f, "Off Duty"),
            Self::SleeperBerth => write!(f, "Sleeper Berth"),
            Self::Driving => write!(f, "Driving"),
            Self::OnDutyNotDriving => write!(f, "On Duty / Not Driving"),
        }
    }
}

impl HoursOfService {
    /// Returns `true` when the driver is within all HOS limits.
    ///
    /// Checks (simplified for the 11-hour / 14-hour / 60-70 hour rules):
    /// * ≤ 11 hours driving in current shift.
    /// * ≤ 14 hours on duty in current 14-hour window.
    /// * ≤ 60 hours on duty in 8-day rolling window.
    #[must_use]
    pub fn is_compliant(&self) -> bool {
        self.driving_hours_current_shift <= 11.0
            && self.on_duty_hours_14h_window <= 14.0
            && self.driving_hours_8day <= 60.0
    }

    /// Hours remaining before the 11-hour driving limit is reached.
    #[must_use]
    pub fn driving_hours_remaining(&self) -> f32 {
        (11.0 - self.driving_hours_current_shift).max(0.0)
    }
}

/// Aggregated driver safety record including event counts and score.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriverRecord {
    /// Associated driver.
    pub driver_id: DriverId,
    /// Safety score 0–100 (100 = perfect, consistent with Samsara methodology).
    pub safety_score: f32,
    /// Number of harsh-braking events in the current period.
    pub harsh_braking_count: u32,
    /// Number of harsh-acceleration events.
    pub harsh_acceleration_count: u32,
    /// Number of harsh-cornering events.
    pub harsh_cornering_count: u32,
    /// Number of speeding events.
    pub speeding_count: u32,
    /// Total distance driven in km during the scoring period.
    pub distance_km: f64,
    /// Start of the scoring period.
    pub period_start: Timestamp,
}

impl DriverRecord {
    /// Create a fresh driver record for the current period.
    pub fn new(driver_id: DriverId) -> Self {
        Self {
            driver_id,
            safety_score: 100.0,
            harsh_braking_count: 0,
            harsh_acceleration_count: 0,
            harsh_cornering_count: 0,
            speeding_count: 0,
            distance_km: 0.0,
            period_start: Utc::now(),
        }
    }

    /// Recompute the safety score from event counts.
    ///
    /// Formula (simplified Samsara-style):
    /// * Start at 100.
    /// * Deduct 5 points per harsh-braking/acceleration event.
    /// * Deduct 3 points per harsh-cornering event.
    /// * Deduct 4 points per speeding event.
    /// * Floor at 0.
    pub fn recompute_score(&mut self) {
        let deductions = (self.harsh_braking_count + self.harsh_acceleration_count) * 5
            + self.harsh_cornering_count * 3
            + self.speeding_count * 4;
        self.safety_score = (100.0_f32 - deductions as f32).max(0.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn driver_full_name() {
        use chrono::NaiveDate;
        let d = Driver::new(
            "Jane",
            "Doe",
            "CDL-12345",
            NaiveDate::from_ymd_opt(2030, 1, 1).expect("valid date"),
            NaiveDate::from_ymd_opt(2028, 6, 1).expect("valid date"),
        );
        assert_eq!(d.full_name(), "Jane Doe");
        assert!(d.is_cdl_valid());
    }

    #[test]
    fn safety_score_deductions() {
        let did = DriverId::new();
        let mut rec = DriverRecord::new(did);
        rec.harsh_braking_count = 2;
        rec.speeding_count = 1;
        rec.recompute_score();
        // 100 - 2*5 - 1*4 = 86
        assert!((rec.safety_score - 86.0).abs() < 0.01);
    }

    #[test]
    fn safety_score_floor_zero() {
        let did = DriverId::new();
        let mut rec = DriverRecord::new(did);
        rec.harsh_braking_count = 100;
        rec.recompute_score();
        assert_eq!(rec.safety_score, 0.0);
    }

    #[test]
    fn hos_compliant() {
        let hos = HoursOfService {
            driver_id: DriverId::new(),
            driving_hours_8day: 40.0,
            driving_hours_current_shift: 8.0,
            on_duty_hours_14h_window: 10.0,
            in_restart: false,
            last_status_change: Utc::now(),
            duty_status: DutyStatus::Driving,
        };
        assert!(hos.is_compliant());
        assert!((hos.driving_hours_remaining() - 3.0).abs() < 0.01);
    }

    #[test]
    fn hos_non_compliant_over_shift_limit() {
        let hos = HoursOfService {
            driver_id: DriverId::new(),
            driving_hours_8day: 40.0,
            driving_hours_current_shift: 12.0, // > 11
            on_duty_hours_14h_window: 13.0,
            in_restart: false,
            last_status_change: Utc::now(),
            duty_status: DutyStatus::Driving,
        };
        assert!(!hos.is_compliant());
        assert_eq!(hos.driving_hours_remaining(), 0.0);
    }
}
