//! Node fault types, and a deterministic injector for the simulated field link.
//!
//! A fault ID is derived from the fault kind, node, and record. The injector
//! and a detector that sees only the resulting telemetry therefore name the
//! same fault the same way, without telling each other about it.

mod injector;
mod scenario;

use std::fmt;

use serde::{Deserialize, Serialize};
use wire_protocol::{NodeId, RecordId};

pub use injector::{Injected, Injector};
pub use scenario::Scenario;

/// A reading is delayed when it takes longer than this many reporting
/// intervals to follow the previous one.
pub const DELAYED_AFTER_INTERVALS: f64 = 1.5;
/// A node is silent when nothing arrives for this many reporting intervals.
pub const SILENT_AFTER_INTERVALS: f64 = 3.0;

/// What went wrong with a node's telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FaultKind {
    /// A reading never arrived.
    Dropped,
    /// A reading arrived well after it was due.
    Delayed,
    /// A reading is outside the sensor's valid range.
    OutOfRange,
    /// The node stopped reporting for several intervals.
    Silent,
}

impl FaultKind {
    /// Name used in fault IDs, scenarios, and the HTTP API.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Dropped => "dropped",
            Self::Delayed => "delayed",
            Self::OutOfRange => "out_of_range",
            Self::Silent => "silent",
        }
    }
}

impl fmt::Display for FaultKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Boot prefix and per-boot sequence number that make up a record ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordNumber {
    /// Boot prefix, in the high eight bytes.
    pub prefix: u64,
    /// Sequence within the boot, in the low eight bytes.
    pub sequence: u64,
}

impl From<RecordId> for RecordNumber {
    fn from(record: RecordId) -> Self {
        let value = u128::from_be_bytes(record.0);
        Self {
            prefix: (value >> 64) as u64,
            sequence: value as u64,
        }
    }
}

impl From<RecordNumber> for RecordId {
    fn from(number: RecordNumber) -> Self {
        let value = u128::from(number.prefix) << 64 | u128::from(number.sequence);
        Self(value.to_be_bytes())
    }
}

/// The ID of a fault: `<kind>-<node>-<boot prefix>-<sequence>`.
///
/// `record` is the affected reading, or the first missing one when several are
/// missing.
pub fn fault_id(kind: FaultKind, node: NodeId, record: RecordNumber) -> String {
    let node = u128::from_be_bytes(node.0);
    format!("{kind}-{node:032x}-{}-{}", record.prefix, record.sequence)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fault_ids_name_kind_node_boot_and_sequence() {
        let record = RecordNumber {
            prefix: 3,
            sequence: 17,
        };
        assert_eq!(RecordNumber::from(RecordId::from(record)), record);
        assert_eq!(
            fault_id(FaultKind::OutOfRange, NodeId([0x0a; 16]), record),
            "out_of_range-0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a-3-17"
        );
    }
}
