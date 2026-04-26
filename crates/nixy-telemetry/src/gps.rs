//! GPS / GNSS telemetry data.

use serde::{Deserialize, Serialize};

/// GNSS receiver fix status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GnssStatus {
    /// No fix acquired.
    NoFix,
    /// 2-D fix (altitude not reliable).
    Fix2D,
    /// 3-D fix (full position with altitude).
    Fix3D,
    /// Differential GNSS (DGNSS/SBAS corrected).
    Differential,
}

/// A single GPS telemetry sample.
///
/// Produced by the GNSS receiver and published on
/// `nixy/{vehicle_id}/telemetry/gps`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GpsData {
    /// WGS-84 latitude in decimal degrees (−90 to +90).
    pub latitude: f64,
    /// WGS-84 longitude in decimal degrees (−180 to +180).
    pub longitude: f64,
    /// Altitude above sea level in metres.
    pub altitude_m: f32,
    /// Ground speed in km/h derived from GNSS Doppler.
    pub speed_kmh: f32,
    /// True heading in degrees (0 = North, clockwise).
    pub heading_deg: f32,
    /// Estimated horizontal accuracy (1-σ) in metres.
    pub accuracy_m: f32,
    /// GNSS fix quality.
    pub status: GnssStatus,
    /// Number of satellites used in the position solution.
    pub satellites_used: u8,
    /// UTC timestamp of this position sample.
    pub timestamp: nixy_common::Timestamp,
}

impl GpsData {
    /// Returns `true` when the fix is 3-D or better.
    #[must_use]
    pub fn has_valid_fix(&self) -> bool {
        matches!(
            self.status,
            GnssStatus::Fix3D | GnssStatus::Differential
        )
    }

    /// Haversine distance in metres between this position and `other`.
    #[must_use]
    pub fn distance_to_m(&self, other: &GpsData) -> f64 {
        const R: f64 = 6_371_000.0; // Earth radius in metres
        let dlat = (other.latitude - self.latitude).to_radians();
        let dlon = (other.longitude - self.longitude).to_radians();
        let lat1 = self.latitude.to_radians();
        let lat2 = other.latitude.to_radians();
        let a = (dlat / 2.0).sin().powi(2)
            + lat1.cos() * lat2.cos() * (dlon / 2.0).sin().powi(2);
        let c = 2.0 * a.sqrt().atan2((1.0 - a).sqrt());
        R * c
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn sample_gps(lat: f64, lon: f64) -> GpsData {
        GpsData {
            latitude: lat,
            longitude: lon,
            altitude_m: 0.0,
            speed_kmh: 0.0,
            heading_deg: 0.0,
            accuracy_m: 5.0,
            status: GnssStatus::Fix3D,
            satellites_used: 8,
            timestamp: Utc::now(),
        }
    }

    #[test]
    fn valid_fix() {
        let gps = sample_gps(51.5, -0.1);
        assert!(gps.has_valid_fix());
    }

    #[test]
    fn no_fix() {
        let mut gps = sample_gps(0.0, 0.0);
        gps.status = GnssStatus::NoFix;
        assert!(!gps.has_valid_fix());
    }

    #[test]
    fn haversine_distance() {
        // London (51.5074° N, 0.1278° W) to Paris (48.8566° N, 2.3522° E) ≈ 341 km
        let london = sample_gps(51.5074, -0.1278);
        let paris = sample_gps(48.8566, 2.3522);
        let dist = london.distance_to_m(&paris);
        assert!(
            (dist - 341_000.0).abs() < 5_000.0,
            "distance {dist:.0} m deviates more than 5 km from expected ~341 km"
        );
    }
}
