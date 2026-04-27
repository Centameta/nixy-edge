//! Safety monitor – aggregates and evaluates safety events from all subsystems.
//!
//! The [`SafetyMonitor`] is the central safety supervisor.  Every subsystem
//! that detects an anomaly submits a [`SafetyEvent`] to the monitor.  The
//! monitor evaluates the accumulated events and, when a fault threshold is
//! exceeded, transitions the system to a safe state.
//!
//! Fault counting and threshold behaviour implement the "Error Detection and
//! Correction" mechanism required by ISO 26262-6 §8.4.

use std::sync::Arc;

use chrono::Utc;
use tokio::sync::Mutex;
use tracing::{error, info, warn};

use nixy_common::{safety::AsilLevel, Timestamp};

/// Category of a safety event.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SafetyEventKind {
    /// Watchdog timer expired (ISO 26262-4 §6.4.5).
    WatchdogTimeout,
    /// Engine coolant temperature exceeded the safety limit.
    CoolantOvertemperature,
    /// Engine speed exceeded the maximum safe limit.
    OverspeedEngine,
    /// Vehicle speed exceeded the geofence or road-speed limit.
    OverspeedVehicle,
    /// An OTA package integrity check failed.
    OtaIntegrityFailure,
    /// A CAN bus communication error was detected (lost frames / bus-off).
    CanBusError,
    /// MQTT connectivity lost for longer than the configured timeout.
    TelemetryLinkLost,
    /// An ASIL-C/D safety-critical operation returned an error.
    SoftwareFault {
        /// Name of the subsystem that raised the fault.
        subsystem: String,
        /// Short description of the fault.
        detail: String,
    },
    /// Low fuel level alert (informational, QM).
    LowFuel,
    /// Generic diagnostic trouble code received.
    ActiveDtc {
        /// SAE J1939 SPN.
        spn: u32,
        /// Failure Mode Indicator.
        fmi: u8,
    },
}

/// A safety event record.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SafetyEvent {
    /// Kind of event.
    pub kind: SafetyEventKind,
    /// ASIL level of the violated safety requirement.
    pub asil: AsilLevel,
    /// UTC timestamp when the event was raised.
    pub timestamp: Timestamp,
    /// Human-readable description.
    pub description: String,
}

impl SafetyEvent {
    /// Construct a new [`SafetyEvent`].
    pub fn new(kind: SafetyEventKind, asil: AsilLevel, description: impl Into<String>) -> Self {
        Self {
            kind,
            asil,
            timestamp: Utc::now(),
            description: description.into(),
        }
    }

    /// Returns `true` for ASIL C or D events that require immediate action.
    #[must_use]
    pub fn is_critical(&self) -> bool {
        self.asil >= AsilLevel::AsilC
    }
}

/// System-wide safety state.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SystemSafetyState {
    /// All monitors nominal.
    Normal,
    /// One or more non-critical faults detected; system continues with warnings.
    Degraded,
    /// Critical fault count exceeded; system must enter safe state.
    SafeState,
}

/// Centralised safety monitor.
///
/// Thread-safe via internal `Arc<Mutex<…>>` so it can be shared across tasks.
#[derive(Clone)]
pub struct SafetyMonitor {
    /// Maximum number of ASIL C/D faults before entering safe state.
    fault_threshold: u32,
    inner: Arc<Mutex<MonitorInner>>,
}

struct MonitorInner {
    events: Vec<SafetyEvent>,
    critical_fault_count: u32,
    system_state: SystemSafetyState,
}

impl SafetyMonitor {
    /// Create a new [`SafetyMonitor`].
    ///
    /// * `fault_threshold` – number of ASIL C/D faults that triggers a safe-state
    ///   transition.
    #[must_use]
    pub fn new(fault_threshold: u32) -> Self {
        Self {
            fault_threshold,
            inner: Arc::new(Mutex::new(MonitorInner {
                events: Vec::new(),
                critical_fault_count: 0,
                system_state: SystemSafetyState::Normal,
            })),
        }
    }

    /// Submit a safety event to the monitor.
    ///
    /// The monitor will:
    /// 1. Record the event.
    /// 2. Increment the critical-fault counter for ASIL C/D events.
    /// 3. Transition the system to [`SystemSafetyState::SafeState`] when the
    ///    threshold is exceeded.
    pub async fn report(&self, event: SafetyEvent) {
        let mut inner = self.inner.lock().await;

        if event.is_critical() {
            inner.critical_fault_count += 1;
            warn!(
                asil = %event.asil,
                kind = ?event.kind,
                description = %event.description,
                fault_count = inner.critical_fault_count,
                "Safety event (critical)"
            );
        } else {
            info!(
                asil = %event.asil,
                kind = ?event.kind,
                description = %event.description,
                "Safety event (informational)"
            );
        }

        inner.events.push(event);

        // Evaluate system state
        if inner.critical_fault_count >= self.fault_threshold {
            if inner.system_state != SystemSafetyState::SafeState {
                error!(
                    fault_count = inner.critical_fault_count,
                    threshold = self.fault_threshold,
                    "CRITICAL fault threshold reached – entering SAFE STATE"
                );
                inner.system_state = SystemSafetyState::SafeState;
            }
        } else if inner.critical_fault_count > 0 {
            inner.system_state = SystemSafetyState::Degraded;
        }
    }

    /// Return the current system safety state.
    pub async fn system_state(&self) -> SystemSafetyState {
        self.inner.lock().await.system_state.clone()
    }

    /// Return all recorded safety events.
    pub async fn events(&self) -> Vec<SafetyEvent> {
        self.inner.lock().await.events.clone()
    }

    /// Return the current count of critical (ASIL C/D) faults.
    pub async fn critical_fault_count(&self) -> u32 {
        self.inner.lock().await.critical_fault_count
    }

    /// Clear all faults and reset to Normal state (e.g., after maintenance).
    ///
    /// **Note**: this operation must be authorised by a qualified technician.
    /// In production it should require an authenticated command.
    pub async fn reset(&self) {
        let mut inner = self.inner.lock().await;
        inner.events.clear();
        inner.critical_fault_count = 0;
        inner.system_state = SystemSafetyState::Normal;
        info!("Safety monitor reset");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn normal_state_initially() {
        let m = SafetyMonitor::new(3);
        assert_eq!(m.system_state().await, SystemSafetyState::Normal);
    }

    #[tokio::test]
    async fn degraded_after_critical_fault() {
        let m = SafetyMonitor::new(3);
        m.report(SafetyEvent::new(
            SafetyEventKind::CoolantOvertemperature,
            AsilLevel::AsilC,
            "Coolant > 107°C",
        ))
        .await;
        assert_eq!(m.system_state().await, SystemSafetyState::Degraded);
    }

    #[tokio::test]
    async fn safe_state_after_threshold() {
        let m = SafetyMonitor::new(2);
        for _ in 0..2 {
            m.report(SafetyEvent::new(
                SafetyEventKind::OverspeedEngine,
                AsilLevel::AsilD,
                "Engine overspeed",
            ))
            .await;
        }
        assert_eq!(m.system_state().await, SystemSafetyState::SafeState);
    }

    #[tokio::test]
    async fn informational_event_no_state_change() {
        let m = SafetyMonitor::new(3);
        m.report(SafetyEvent::new(
            SafetyEventKind::LowFuel,
            AsilLevel::Qm,
            "Fuel < 10%",
        ))
        .await;
        assert_eq!(m.system_state().await, SystemSafetyState::Normal);
        assert_eq!(m.critical_fault_count().await, 0);
    }

    #[tokio::test]
    async fn reset_clears_state() {
        let m = SafetyMonitor::new(2);
        m.report(SafetyEvent::new(
            SafetyEventKind::CanBusError,
            AsilLevel::AsilD,
            "Bus-off",
        ))
        .await;
        m.reset().await;
        assert_eq!(m.system_state().await, SystemSafetyState::Normal);
        assert_eq!(m.critical_fault_count().await, 0);
    }
}
