//! Error types for the nixy-edge platform.
//!
//! All public API functions return [`Result<T>`](Result), which is an alias for
//! `std::result::Result<T, EdgeError>`.  This ensures that error paths are always
//! explicit, in accordance with ISO 26262 requirements for fault handling.

use thiserror::Error;

/// Unified error type for the nixy-edge platform.
///
/// Every subsystem maps its internal failures to one of these variants so that
/// callers can handle errors at the appropriate safety level.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum EdgeError {
    /// A safety-critical invariant was violated.
    ///
    /// When this error is raised the system MUST enter a safe state immediately.
    /// Corresponds to ISO 26262-6 §8.4.
    #[error("Safety violation (ASIL {asil:?}): {message}")]
    SafetyViolation {
        /// The ASIL level of the violated safety requirement.
        asil: crate::safety::AsilLevel,
        /// Human-readable description of the violation.
        message: String,
    },

    /// An error originating from the CAN bus layer.
    #[error("CAN bus error: {0}")]
    CanBus(String),

    /// An error originating from the MQTT subsystem.
    #[error("MQTT error: {0}")]
    Mqtt(String),

    /// An error originating from the OTA subsystem.
    #[error("OTA error: {0}")]
    Ota(String),

    /// An error originating from the telemetry pipeline.
    #[error("Telemetry error: {0}")]
    Telemetry(String),

    /// An error originating from fleet-management operations.
    #[error("Fleet error: {0}")]
    Fleet(String),

    /// A configuration file could not be parsed or a required value was missing.
    #[error("Configuration error: {0}")]
    Config(String),

    /// An underlying I/O error.
    #[error("I/O error: {source}")]
    Io {
        /// The originating I/O error.
        #[from]
        source: std::io::Error,
    },

    /// A data serialisation or deserialisation error.
    #[error("Serialization error: {0}")]
    Serialization(String),

    /// Received data did not pass validation.
    #[error("Invalid data: {0}")]
    InvalidData(String),

    /// An operation did not complete within the allowed time window.
    ///
    /// Timeout handling is safety-critical: ISO 26262-6 §8.4.7.
    #[error("Timeout: {0}")]
    Timeout(String),

    /// The hardware watchdog timer expired without being refreshed.
    ///
    /// The system must perform an orderly shutdown or reset.
    #[error("Watchdog timeout — system must enter safe state")]
    WatchdogTimeout,

    /// Package integrity check failed (OTA hash mismatch).
    #[error("Package integrity error: {0}")]
    Integrity(String),
}

/// Convenience `Result` alias used throughout the nixy-edge workspace.
pub type Result<T> = std::result::Result<T, EdgeError>;
