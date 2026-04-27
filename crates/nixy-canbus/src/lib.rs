//! `nixy-canbus`: CAN bus and J1939 protocol support for nixy-edge.
//!
//! This crate provides:
//!
//! * **[`CanFrame`]** – raw CAN frame representation (11-bit and 29-bit IDs).
//! * **[`J1939Frame`]** – parsed J1939 message (PGN, SA, DA, payload).
//! * **[`J1939Signal`]** – decoded engineering-unit values from PGN data.
//! * **[`CanInterface`]** – trait abstracting the physical CAN interface so
//!   that production code (using `socketcan`) and tests (using a mock) share
//!   the same API.
//!
//! # Standards references
//!
//! | Standard | Topic |
//! |----------|-------|
//! | SAE J1939 | Heavy-duty vehicle network protocol |
//! | SAE J1939-21 | Data link layer |
//! | SAE J1939-71 | Vehicle application layer |
//! | SAE J1939-73 | Diagnostics (DM messages) |
//! | ISO 11898 | CAN physical and data-link layer |
//! | ISO 26262-6 | Software-level safety requirements |

pub mod frame;
pub mod j1939;

pub use frame::{CanFrame, CanIdFormat};
pub use j1939::{J1939Frame, J1939Signal, Pgn};

/// Abstraction over a physical or virtual CAN bus interface.
///
/// Implement this trait for `socketcan` (Linux) or any mock/stub needed for
/// unit testing.  The trait is `Send + Sync` so it can be shared across async
/// tasks.
pub trait CanInterface: Send + Sync {
    /// Receive the next CAN frame, blocking until one arrives.
    ///
    /// # Errors
    /// Returns [`nixy_common::EdgeError::CanBus`] on hardware or I/O failure.
    fn recv(&self) -> nixy_common::Result<CanFrame>;

    /// Transmit a CAN frame onto the bus.
    ///
    /// # Errors
    /// Returns [`nixy_common::EdgeError::CanBus`] on hardware or I/O failure.
    fn send(&self, frame: &CanFrame) -> nixy_common::Result<()>;
}
