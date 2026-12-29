//! Node fault types, and a deterministic injector for the simulated field link.
//!
//! A fault ID is derived from the fault kind, node, and record. The injector
//! and a detector that sees only the resulting telemetry therefore name the
//! same fault the same way, without telling each other about it.

mod injector;
mod scenario;

use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};
use wire_protocol::{NodeId, RecordId};

pub use injector::{Injected, Injector};
pub use scenario::Scenario;

/// A reading is delayed when it takes longer than this many reporting
/// intervals to follow the previous one.
///
/// The threshold is set to 1.95 intervals to provide headroom for the
/// firmware's measurement overhead (~10 ms at 200 ms interval) and
/// scheduling jitter on loaded CI runners, while still detecting the
/// benchmark's injected delayed faults (which hold for 1.0 intervals,
/// producing a 2.0-interval gap).
pub const DELAYED_AFTER_INTERVALS: f64 = 1.95;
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

impl FromStr for FaultKind {
    type Err = String;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        [Self::Dropped, Self::Delayed, Self::OutOfRange, Self::Silent]
            .into_iter()
            .find(|kind| kind.name() == name)
            .ok_or_else(|| format!("unknown fault kind {name:?}"))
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

impl RecordNumber {
    /// The record after this one in the same boot.
    pub const fn next(self) -> Self {
        Self {
            prefix: self.prefix,
            sequence: self.sequence.saturating_add(1),
        }
    }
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

/// A detected fault, as the fleet server stores and serves it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fault {
    /// ID from [`fault_id`], unique per fault.
    pub fault_id: String,
    /// Kind of fault.
    pub kind: FaultKind,
    /// Affected node.
    pub node: NodeId,
    /// Affected reading, or the first missing one.
    pub record: RecordId,
    /// When the fault was detected, in Unix milliseconds.
    pub detected_at_ms: i64,
    /// Evidence for the fault, for people.
    pub detail: String,
}

impl Fault {
    /// Create a fault and derive its ID.
    pub fn new(
        kind: FaultKind,
        node: NodeId,
        record: RecordNumber,
        detected_at_ms: i64,
        detail: String,
    ) -> Self {
        Self {
            fault_id: fault_id(kind, node, record),
            kind,
            node,
            record: record.into(),
            detected_at_ms,
            detail,
        }
    }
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
        assert_eq!("out_of_range".parse(), Ok(FaultKind::OutOfRange));
        assert!("jitter".parse::<FaultKind>().is_err());
    }

    #[test]
    fn dashboard_fixture_matches_the_served_format() {
        const FIXTURE: &str = include_str!("../../../bench/fixtures/dashboard/faults.json");
        let faults: Vec<Fault> = serde_json::from_str(FIXTURE).expect("fixture is valid");
        assert_eq!(faults.len(), 4);
        for fault in faults {
            let expected = fault_id(fault.kind, fault.node, fault.record.into());
            assert_eq!(fault.fault_id, expected);
        }
    }
}
