//! Vehicle registry – stores and queries fleet vehicle records.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use nixy_common::{DeviceId, Timestamp, VehicleId};

/// Operational status of a fleet vehicle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VehicleStatus {
    /// Vehicle is active and in service.
    Active,
    /// Vehicle is parked / engine off.
    Parked,
    /// Vehicle is undergoing maintenance.
    InMaintenance,
    /// Vehicle has been retired from the fleet.
    Retired,
    /// Vehicle status is unknown (no recent telemetry).
    Unknown,
}

/// A vehicle record in the fleet registry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Vehicle {
    /// Unique fleet identifier.
    pub id: VehicleId,
    /// ISO 3779 Vehicle Identification Number.
    pub vin: String,
    /// Vehicle make (e.g., `"Volvo"`).
    pub make: String,
    /// Vehicle model (e.g., `"FH 16"`).
    pub model: String,
    /// Model year.
    pub year: u16,
    /// Vehicle class (e.g., `"Class 8 Heavy Truck"`).
    pub vehicle_class: String,
    /// Identifier of the edge device installed in this vehicle.
    pub device_id: Option<DeviceId>,
    /// Current operational status.
    pub status: VehicleStatus,
    /// Odometer reading in kilometres (updated from telemetry).
    pub odometer_km: f64,
    /// Engine hours (updated from telemetry).
    pub engine_hours: f32,
    /// When the vehicle was added to the registry.
    pub created_at: Timestamp,
    /// When the vehicle record was last updated.
    pub updated_at: Timestamp,
}

impl Vehicle {
    /// Create a new vehicle record with sensible defaults.
    pub fn new(
        vin: impl Into<String>,
        make: impl Into<String>,
        model: impl Into<String>,
        year: u16,
    ) -> Self {
        let now = Utc::now();
        Self {
            id: VehicleId::new(),
            vin: vin.into(),
            make: make.into(),
            model: model.into(),
            year,
            vehicle_class: String::new(),
            device_id: None,
            status: VehicleStatus::Unknown,
            odometer_km: 0.0,
            engine_hours: 0.0,
            created_at: now,
            updated_at: now,
        }
    }

    /// Update the odometer and engine-hours from a telemetry snapshot.
    pub fn update_from_telemetry(&mut self, odometer_km: f64, engine_hours: f32) {
        self.odometer_km = odometer_km;
        self.engine_hours = engine_hours;
        self.updated_at = Utc::now();
    }
}

/// In-memory fleet vehicle registry.
///
/// In production this would be backed by a persistent store (SQLite or
/// a remote database).  The in-memory implementation is sufficient for
/// the edge daemon which manages a single vehicle's local state.
#[derive(Debug, Default)]
pub struct VehicleRegistry {
    vehicles: HashMap<VehicleId, Vehicle>,
}

impl VehicleRegistry {
    /// Create an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add or replace a vehicle record.
    pub fn register(&mut self, vehicle: Vehicle) {
        self.vehicles.insert(vehicle.id.clone(), vehicle);
    }

    /// Look up a vehicle by its unique ID.
    #[must_use]
    pub fn get(&self, id: &VehicleId) -> Option<&Vehicle> {
        self.vehicles.get(id)
    }

    /// Look up a vehicle by VIN.
    #[must_use]
    pub fn get_by_vin(&self, vin: &str) -> Option<&Vehicle> {
        self.vehicles.values().find(|v| v.vin == vin)
    }

    /// Return all vehicles with the given status.
    #[must_use]
    pub fn by_status(&self, status: VehicleStatus) -> Vec<&Vehicle> {
        self.vehicles
            .values()
            .filter(|v| v.status == status)
            .collect()
    }

    /// Total number of vehicles in the registry.
    #[must_use]
    pub fn count(&self) -> usize {
        self.vehicles.len()
    }

    /// Remove a vehicle by ID.  Returns the removed record if it existed.
    pub fn deregister(&mut self, id: &VehicleId) -> Option<Vehicle> {
        self.vehicles.remove(id)
    }

    /// Mutable reference to a vehicle (e.g., to update telemetry).
    pub fn get_mut(&mut self, id: &VehicleId) -> Option<&mut Vehicle> {
        self.vehicles.get_mut(id)
    }

    /// Last-updated timestamp across all vehicles (useful for cache busting).
    #[must_use]
    pub fn last_updated(&self) -> Option<DateTime<Utc>> {
        self.vehicles.values().map(|v| v.updated_at).max()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_and_retrieve() {
        let mut registry = VehicleRegistry::new();
        let v = Vehicle::new("1HGCM82633A004352", "Honda", "Accord", 2020);
        let id = v.id.clone();
        registry.register(v);

        assert_eq!(registry.count(), 1);
        let found = registry.get(&id).expect("vehicle should exist");
        assert_eq!(found.vin, "1HGCM82633A004352");
    }

    #[test]
    fn lookup_by_vin() {
        let mut registry = VehicleRegistry::new();
        let v = Vehicle::new("1HGCM82633A004352", "Honda", "Accord", 2020);
        registry.register(v);

        assert!(registry.get_by_vin("1HGCM82633A004352").is_some());
        assert!(registry.get_by_vin("NOTAVIN00000000000").is_none());
    }

    #[test]
    fn deregister() {
        let mut registry = VehicleRegistry::new();
        let v = Vehicle::new("1HGCM82633A004352", "Honda", "Accord", 2020);
        let id = v.id.clone();
        registry.register(v);
        let removed = registry.deregister(&id);
        assert!(removed.is_some());
        assert_eq!(registry.count(), 0);
    }

    #[test]
    fn filter_by_status() {
        let mut registry = VehicleRegistry::new();
        let mut v1 = Vehicle::new("1HGCM82633A004352", "Honda", "Accord", 2020);
        v1.status = VehicleStatus::Active;
        let mut v2 = Vehicle::new("2HGCM82633A004353", "Toyota", "Camry", 2021);
        v2.status = VehicleStatus::InMaintenance;
        registry.register(v1);
        registry.register(v2);

        let active = registry.by_status(VehicleStatus::Active);
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].make, "Honda");
    }
}
