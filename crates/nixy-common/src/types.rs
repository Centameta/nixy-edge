//! Fundamental domain types shared across the nixy-edge workspace.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A UTC timestamp.
pub type Timestamp = DateTime<Utc>;

/// Returns the current UTC time.
#[must_use]
pub fn now() -> Timestamp {
    Utc::now()
}

// ── VehicleId ────────────────────────────────────────────────────────────────

/// Unique identifier for a vehicle.
///
/// Internally wraps a [`Uuid`] (v4) to guarantee global uniqueness without
/// requiring a central registry.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct VehicleId(pub Uuid);

impl VehicleId {
    /// Generate a new random [`VehicleId`].
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }

    /// Parse a [`VehicleId`] from a UUID string.
    ///
    /// # Errors
    /// Returns a [`uuid::Error`] if the string is not a valid UUID.
    pub fn from_str(s: &str) -> Result<Self, uuid::Error> {
        Uuid::parse_str(s).map(Self)
    }
}

impl Default for VehicleId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for VehicleId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

// ── DriverId ─────────────────────────────────────────────────────────────────

/// Unique identifier for a driver.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DriverId(pub Uuid);

impl DriverId {
    /// Generate a new random [`DriverId`].
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }

    /// Parse a [`DriverId`] from a UUID string.
    ///
    /// # Errors
    /// Returns a [`uuid::Error`] if the string is not a valid UUID.
    pub fn from_str(s: &str) -> Result<Self, uuid::Error> {
        Uuid::parse_str(s).map(Self)
    }
}

impl Default for DriverId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for DriverId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

// ── DeviceId ─────────────────────────────────────────────────────────────────

/// Unique identifier for an edge device (telematics control unit).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DeviceId(pub Uuid);

impl DeviceId {
    /// Generate a new random [`DeviceId`].
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for DeviceId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for DeviceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

// ── VIN ──────────────────────────────────────────────────────────────────────

/// Vehicle Identification Number (VIN) – 17-character alphanumeric string
/// as defined by ISO 3779 / SAE J1045.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Vin(String);

impl Vin {
    /// Parse and validate a VIN string.
    ///
    /// # Errors
    /// Returns `Err` if the string is not exactly 17 ASCII alphanumeric
    /// characters (excluding I, O, Q per ISO 3779).
    pub fn new(vin: impl Into<String>) -> crate::Result<Self> {
        let vin = vin.into();
        if vin.len() != 17 {
            return Err(crate::EdgeError::InvalidData(format!(
                "VIN must be exactly 17 characters, got {}",
                vin.len()
            )));
        }
        let invalid: Vec<char> = vin
            .chars()
            .filter(|c| {
                !c.is_ascii_alphanumeric()
                    || (c.is_ascii_alphabetic()
                        && matches!(c.to_ascii_uppercase(), 'I' | 'O' | 'Q'))
            })
            .collect();
        if !invalid.is_empty() {
            return Err(crate::EdgeError::InvalidData(format!(
                "VIN contains invalid characters: {invalid:?}"
            )));
        }
        Ok(Self(vin.to_uppercase()))
    }

    /// Return the raw VIN string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for Vin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vehicle_id_roundtrip() {
        let id = VehicleId::new();
        let s = id.to_string();
        let parsed = VehicleId::from_str(&s).expect("valid uuid");
        assert_eq!(id, parsed);
    }

    #[test]
    fn vin_valid() {
        let vin = Vin::new("1HGCM82633A004352").expect("valid VIN");
        assert_eq!(vin.as_str(), "1HGCM82633A004352");
    }

    #[test]
    fn vin_too_short() {
        assert!(Vin::new("SHORT").is_err());
    }

    #[test]
    fn vin_invalid_chars() {
        assert!(Vin::new("1HGCM8263OAOO4352").is_err()); // 'O' is forbidden
    }

    #[test]
    fn vin_lowercase_forbidden() {
        assert!(Vin::new("1HGCM82633a00i352").is_err()); // lowercase 'i' is forbidden
    }
}
