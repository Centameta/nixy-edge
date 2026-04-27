//! Application configuration – loaded from a TOML file.

use serde::Deserialize;

use nixy_mqtt::MqttConfig;
use nixy_ota::OtaConfig;

/// Root configuration for the nixy-edge daemon.
///
/// Load with [`AppConfig::from_file`].
///
/// Example `config.toml`:
///
/// ```toml
/// [vehicle]
/// vin = "1HGCM82633A004352"
/// make = "Volvo"
/// model = "FH 16"
/// year = 2023
///
/// [mqtt]
/// host = "mqtt.nixy-edge.io"
/// port = 1883
/// client_id = "nixy-edge-001"
///
/// [ota]
/// server_url = "https://update.nixy-edge.io"
/// current_version = "1.0.0"
///
/// [safety]
/// watchdog_timeout_secs = 30
/// max_fault_count = 5
///
/// [canbus]
/// interface = "can0"
/// ```
#[derive(Debug, Clone, Deserialize)]
pub struct AppConfig {
    /// Vehicle static information.
    pub vehicle: VehicleConfig,
    /// MQTT broker connection parameters.
    pub mqtt: MqttConfig,
    /// OTA update manager configuration.
    pub ota: OtaConfig,
    /// Safety monitor configuration.
    pub safety: SafetyConfig,
    /// CAN bus interface configuration.
    pub canbus: CanbusConfig,
}

/// Static vehicle metadata.
#[derive(Debug, Clone, Deserialize)]
pub struct VehicleConfig {
    /// ISO 3779 Vehicle Identification Number.
    pub vin: String,
    /// Vehicle make (e.g., `"Volvo"`).
    pub make: String,
    /// Vehicle model (e.g., `"FH 16"`).
    pub model: String,
    /// Model year.
    pub year: u16,
}

/// Safety monitor tuning parameters.
#[derive(Debug, Clone, Deserialize)]
pub struct SafetyConfig {
    /// Watchdog timeout in seconds (ISO 26262-4 §6.4.5).
    #[serde(default = "SafetyConfig::default_watchdog")]
    pub watchdog_timeout_secs: u64,
    /// Number of ASIL C/D faults before entering safe state.
    #[serde(default = "SafetyConfig::default_fault_count")]
    pub max_fault_count: u32,
}

impl SafetyConfig {
    fn default_watchdog() -> u64 {
        30
    }
    fn default_fault_count() -> u32 {
        5
    }
}

/// CAN bus interface configuration.
#[derive(Debug, Clone, Deserialize)]
pub struct CanbusConfig {
    /// Linux SocketCAN interface name (e.g., `"can0"`).
    #[serde(default = "CanbusConfig::default_interface")]
    pub interface: String,
    /// CAN bus bit rate in bits/second (e.g., 250_000 for J1939).
    #[serde(default = "CanbusConfig::default_bitrate")]
    pub bitrate: u32,
}

impl CanbusConfig {
    fn default_interface() -> String {
        "can0".into()
    }
    fn default_bitrate() -> u32 {
        250_000
    }
}

impl AppConfig {
    /// Load configuration from a TOML file at the given path.
    ///
    /// # Errors
    /// Returns an error if the file cannot be read or the TOML is invalid.
    pub fn from_file(path: &std::path::Path) -> nixy_common::Result<Self> {
        let content = std::fs::read_to_string(path)?;
        toml::from_str(&content).map_err(|e| nixy_common::EdgeError::Config(e.to_string()))
    }

    /// Load configuration from a TOML string (useful for testing).
    ///
    /// # Errors
    /// Returns an error if the TOML is invalid.
    #[allow(dead_code)]
    pub fn from_str(toml: &str) -> nixy_common::Result<Self> {
        toml::from_str(toml).map_err(|e| nixy_common::EdgeError::Config(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_CONFIG: &str = r#"
[vehicle]
vin = "1HGCM82633A004352"
make = "Volvo"
model = "FH 16"
year = 2023

[mqtt]
host = "localhost"
port = 1883
client_id = "nixy-edge-test"

[ota]
server_url = "https://update.nixy-edge.io"
current_version = "1.0.0"

[safety]
watchdog_timeout_secs = 30
max_fault_count = 5

[canbus]
interface = "can0"
bitrate = 250000
"#;

    #[test]
    fn parse_sample_config() {
        let cfg = AppConfig::from_str(SAMPLE_CONFIG).expect("valid config");
        assert_eq!(cfg.vehicle.vin, "1HGCM82633A004352");
        assert_eq!(cfg.mqtt.host, "localhost");
        assert_eq!(cfg.mqtt.port, 1883);
        assert_eq!(cfg.ota.current_version, "1.0.0");
        assert_eq!(cfg.safety.max_fault_count, 5);
        assert_eq!(cfg.canbus.interface, "can0");
    }
}
