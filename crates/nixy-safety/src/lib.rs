//! `nixy-safety`: ISO 26262 safety monitor, software watchdog, and FMEA support.
//!
//! This crate implements the **safety supervision layer** of nixy-edge, which
//! must meet **ASIL C–D** requirements as defined in ISO 26262.
//!
//! # Responsibilities
//!
//! * **[`SafetyMonitor`]** – aggregates safety events from all subsystems,
//!   evaluates severity thresholds, and triggers safe-state transitions.
//! * **[`Watchdog`]** – software watchdog timer that detects subsystem hangs.
//! * **Failure Mode and Effects Analysis (FMEA)** data structures – document
//!   potential failure modes and their mitigations.
//!
//! # Standards references
//!
//! | Standard | Section | Topic |
//! |----------|---------|-------|
//! | ISO 26262-6 | §8.4 | Software error detection mechanisms |
//! | ISO 26262-6 | §9 | Software integration and testing |
//! | ISO 26262-4 | §6.4.5 | Watchdog supervisor |
//! | ISO 26262-9 | §8 | Safety analysis (FMEA) |
//! | MISRA C:2012 | Rule 15.5 | Single exit point for functions |

pub mod monitor;
pub mod watchdog;

pub use monitor::{SafetyEvent, SafetyEventKind, SafetyMonitor, SystemSafetyState};
pub use watchdog::Watchdog;
