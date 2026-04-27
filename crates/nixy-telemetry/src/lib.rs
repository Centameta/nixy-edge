//! `nixy-telemetry`: Vehicle telemetry data structures and collection pipeline.
//!
//! This crate defines the rich telemetry models produced by the nixy-edge
//! daemon and consumed by the MQTT publisher, fleet manager, and safety
//! monitor.
//!
//! The data models cover the most important signals tracked by competing
//! platforms (Geotab, Samsara, Sibros, Motive, Fleetio):
//!
//! * GPS position, heading, speed, accuracy
//! * Engine metrics (RPM, torque, coolant temp, oil pressure)
//! * Fuel (level, consumption rate, total consumed)
//! * Driver behaviour events (harsh braking, acceleration, cornering)
//! * Vehicle state (odometer, hours, DTC count)

pub mod driver_event;
pub mod engine;
pub mod gps;
pub mod vehicle;

pub use driver_event::{DriverEvent, DriverEventKind};
pub use engine::{EngineData, FuelData};
pub use gps::{GnssStatus, GpsData};
pub use vehicle::VehicleState;
