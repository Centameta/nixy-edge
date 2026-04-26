//! Automotive safety constructs aligned with ISO 26262.
//!
//! This module defines the **ASIL (Automotive Safety Integrity Level)** taxonomy
//! and related types used to classify components, signals, and operations by their
//! safety criticality.
//!
//! Reference: ISO 26262-1:2018, Table 4 – ASIL determination.

use serde::{Deserialize, Serialize};

/// Automotive Safety Integrity Level (ASIL) as defined in ISO 26262-1.
///
/// The levels are ordered from lowest (`Qm`) to highest (`AsilD`) safety
/// integrity.  A higher level implies stricter development, verification, and
/// validation requirements.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum AsilLevel {
    /// **QM** – Quality Management only; no specific safety requirement.
    Qm,
    /// **ASIL A** – Lowest safety integrity level.
    AsilA,
    /// **ASIL B** – Moderate safety integrity level.
    AsilB,
    /// **ASIL C** – High safety integrity level.  Safety mechanisms required.
    AsilC,
    /// **ASIL D** – Highest safety integrity level.  Strictest requirements.
    AsilD,
}

impl std::fmt::Display for AsilLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AsilLevel::Qm => write!(f, "QM"),
            AsilLevel::AsilA => write!(f, "ASIL A"),
            AsilLevel::AsilB => write!(f, "ASIL B"),
            AsilLevel::AsilC => write!(f, "ASIL C"),
            AsilLevel::AsilD => write!(f, "ASIL D"),
        }
    }
}

/// Classification of a system component or operation by its safety requirements.
///
/// Every safety-relevant component in nixy-edge is tagged with a [`SafetyClass`]
/// that records its ASIL level, a description, and the normative standard
/// reference (e.g., `"ISO 26262-6:2018"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SafetyClass {
    /// The ASIL level assigned to this component.
    pub asil: AsilLevel,
    /// Human-readable description of the safety requirement.
    pub description: String,
    /// Normative standard reference (e.g., `"ISO 26262-6:2018 §8.4"`).
    pub standard_ref: String,
}

impl SafetyClass {
    /// Create a new [`SafetyClass`].
    pub fn new(
        asil: AsilLevel,
        description: impl Into<String>,
        standard_ref: impl Into<String>,
    ) -> Self {
        Self {
            asil,
            description: description.into(),
            standard_ref: standard_ref.into(),
        }
    }

    /// Returns `true` when this component is ASIL C or higher.
    ///
    /// Components at ASIL C–D require the most rigorous safety mechanisms,
    /// including independent monitoring, redundancy, and formal verification.
    #[must_use]
    pub fn is_safety_critical(&self) -> bool {
        self.asil >= AsilLevel::AsilC
    }
}

/// Diagnostic Trouble Code (DTC) following SAE J1939-73 / ISO 15765-3.
///
/// A DTC is generated whenever a fault is detected.  It is logged, reported
/// over MQTT, and (where applicable) broadcast on the J1939 DM1 PGN.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticTroubleCode {
    /// Suspect Parameter Number (SPN) identifying the failing component.
    pub spn: u32,
    /// Failure Mode Indicator (FMI) describing the nature of the fault.
    pub fmi: u8,
    /// Human-readable description.
    pub description: String,
    /// Safety level of the fault.
    pub asil: AsilLevel,
}

impl DiagnosticTroubleCode {
    /// Create a new DTC.
    pub fn new(spn: u32, fmi: u8, description: impl Into<String>, asil: AsilLevel) -> Self {
        Self {
            spn,
            fmi,
            description: description.into(),
            asil,
        }
    }
}

impl std::fmt::Display for DiagnosticTroubleCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "DTC SPN={} FMI={} [{}] – {}",
            self.spn, self.fmi, self.asil, self.description
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asil_ordering() {
        assert!(AsilLevel::Qm < AsilLevel::AsilA);
        assert!(AsilLevel::AsilA < AsilLevel::AsilB);
        assert!(AsilLevel::AsilB < AsilLevel::AsilC);
        assert!(AsilLevel::AsilC < AsilLevel::AsilD);
    }

    #[test]
    fn safety_critical_threshold() {
        let sc_b = SafetyClass::new(AsilLevel::AsilB, "test", "ISO 26262");
        let sc_c = SafetyClass::new(AsilLevel::AsilC, "test", "ISO 26262");
        let sc_d = SafetyClass::new(AsilLevel::AsilD, "test", "ISO 26262");
        assert!(!sc_b.is_safety_critical());
        assert!(sc_c.is_safety_critical());
        assert!(sc_d.is_safety_critical());
    }

    #[test]
    fn dtc_display() {
        let dtc = DiagnosticTroubleCode::new(190, 0, "Engine speed sensor failure", AsilLevel::AsilD);
        let s = dtc.to_string();
        assert!(s.contains("SPN=190"));
        assert!(s.contains("FMI=0"));
    }
}
