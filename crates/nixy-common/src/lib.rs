//! `nixy-common`: Shared types, error handling, and automotive-safety constructs.
//!
//! This crate is the foundation of the **nixy-edge** platform.  It defines the
//! core vocabulary shared by every other crate and applies the safety-engineering
//! principles mandated by:
//!
//! * **ISO 26262** – Functional Safety for Road Vehicles
//! * **ASIL C–D** – Automotive Safety Integrity Levels C and D
//! * **ISO 9001** – Quality Management Systems
//! * **MISRA** – Motor Industry Software Reliability Association guidelines
//!
//! # Design rules (MISRA-inspired for Rust)
//!
//! * No `unsafe` blocks anywhere in the workspace (`deny(unsafe_code)`).
//! * No implicit panics: `unwrap` / `expect` are forbidden in non-test code.
//! * All `Result` and `Option` values are handled explicitly.
//! * Every public item is documented.

pub mod error;
pub mod safety;
pub mod types;

pub use error::{EdgeError, Result};
pub use safety::{AsilLevel, SafetyClass};
pub use types::{DeviceId, DriverId, Timestamp, VehicleId};
