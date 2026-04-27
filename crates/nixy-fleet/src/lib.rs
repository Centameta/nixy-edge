//! `nixy-fleet`: Fleet management – vehicle registry, driver management,
//! maintenance scheduling, and alert generation.
//!
//! This crate provides the fleet-management features comparable to those
//! offered by **Geotab**, **Samsara**, **Motive**, and **Fleetio**:
//!
//! * **Vehicle registry** – register, update, and query vehicles by ID or VIN.
//! * **Driver management** – driver records, HOS (Hours-of-Service) tracking,
//!   and safety-score computation.
//! * **Maintenance scheduling** – preventive maintenance intervals, work orders,
//!   and inspection records (Fleetio-style).
//! * **Alert management** – rule-based alerting for geofencing, speeding,
//!   maintenance due dates, and DTC thresholds.

pub mod alert;
pub mod driver;
pub mod maintenance;
pub mod vehicle;

pub use alert::{Alert, AlertKind, AlertSeverity};
pub use driver::{Driver, DriverRecord, HoursOfService};
pub use maintenance::{InspectionReport, MaintenanceRecord, MaintenanceSchedule};
pub use vehicle::{Vehicle, VehicleRegistry, VehicleStatus};
