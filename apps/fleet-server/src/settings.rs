//! Decides when a node must be sent its reporting settings again.
//!
//! A node keeps its settings in memory only. When it restarts it goes back to
//! the interval in its firmware, and settings published while it was off are
//! lost. The server therefore watches the boot prefix in each node's record
//! IDs, stops calling the settings applied when the node restarts, and sends
//! them again until the node confirms them.

use std::{collections::BTreeMap, num::NonZeroU32};

use node_faults::RecordNumber;
use wire_protocol::{NodeId, Reading, ReportingConfig};

/// Shortest reporting interval the server accepts. The reference node needs
/// about this long to measure and send one reading.
pub const MIN_INTERVAL_MS: u32 = 10;
/// Longest reporting interval the server accepts: one day.
pub const MAX_INTERVAL_MS: u32 = 86_400_000;
/// Largest step from the current revision to a requested one. A node refuses
/// every revision that is not higher than its own, so one request near the
/// end of the range would block all later ones.
pub const MAX_REVISION_STEP: u32 = 1_000_000;

/// Wait before the first repeat; each later wait is twice as long.
const FIRST_WAIT_MS: i64 = 5_000;
/// Longest wait between two repeats.
const MAX_WAIT_MS: i64 = 300_000;
/// Repeats to a node that may already have the settings, because it restarted
/// at an unknown time or not at all. A node ignores settings it already has.
const UNKNOWN_BOOT_REPEATS: u32 = 3;

/// A confirmation this close before the first reading of a new boot may
/// already belong to that boot.
pub const CONFIRMATION_LEAD_MS: i64 = 10_000;

/// Explains why settings are outside the accepted range.
pub fn check_limits(
    current_revision: u32,
    revision: NonZeroU32,
    interval_ms: NonZeroU32,
) -> Result<(), String> {
    if !(MIN_INTERVAL_MS..=MAX_INTERVAL_MS).contains(&interval_ms.get()) {
        return Err(format!(
            "interval_ms must be from {MIN_INTERVAL_MS} to {MAX_INTERVAL_MS}"
        ));
    }
    let highest = current_revision.saturating_add(MAX_REVISION_STEP);
    if revision.get() > highest {
        return Err(format!(
            "revision must be at most {highest}, {MAX_REVISION_STEP} above the current one"
        ));
    }
    Ok(())
}

/// What the server knows about the settings each node is running.
#[derive(Debug, Default)]
pub struct Settings {
    nodes: BTreeMap<[u8; 16], Node>,
}

#[derive(Debug)]
struct Node {
    /// Boot prefix of the newest reading.
    boot: u64,
    /// When the gateway received the newest reading.
    received_at_ms: i64,
    /// When this server last heard from the node.
    heard_at_ms: i64,
    applied: Applied,
    confirmed_at_ms: Option<i64>,
    /// The last repeat, if the node has not confirmed it.
    sent: Option<Sent>,
}

/// Whether the node still runs the settings it confirmed last.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Applied {
    /// It confirmed them in this boot.
    Yes,
    /// It may have, or it was already running when this server started.
    Unknown,
    /// It restarted since.
    No,
}

#[derive(Debug, Clone, Copy)]
struct Sent {
    revision: NonZeroU32,
    at_ms: i64,
    wait_ms: i64,
    count: u32,
}

impl Settings {
    /// Notes a reading that the gateway received at `received_at_ms`.
    pub fn heard(&mut self, reading: &Reading, received_at_ms: i64, now_ms: i64) {
        let boot = RecordNumber::from(reading.record).prefix;
        let node = self.nodes.entry(reading.node.0).or_insert(Node {
            boot,
            received_at_ms,
            heard_at_ms: now_ms,
            applied: Applied::Unknown,
            confirmed_at_ms: None,
            sent: None,
        });
        node.heard_at_ms = now_ms;
        // The gateway may still hold readings from an earlier boot.
        if received_at_ms < node.received_at_ms {
            return;
        }
        node.received_at_ms = received_at_ms;
        if node.boot != boot {
            node.boot = boot;
            let recent = |at_ms| now_ms.saturating_sub(at_ms) < CONFIRMATION_LEAD_MS;
            node.applied = if node.confirmed_at_ms.is_some_and(recent) {
                Applied::Unknown
            } else {
                Applied::No
            };
            node.sent = None;
        }
    }

    /// Notes that the node confirmed the settings the server has stored.
    pub fn confirmed(&mut self, node: NodeId, now_ms: i64) {
        if let Some(node) = self.nodes.get_mut(&node.0) {
            node.applied = Applied::Yes;
            node.confirmed_at_ms = Some(now_ms);
            node.sent = None;
        }
    }

    /// Whether the node restarted and has not confirmed its settings since.
    pub fn is_lost(&self, node: &[u8; 16]) -> bool {
        self.nodes
            .get(node)
            .is_some_and(|node| node.applied == Applied::No)
    }

    /// Whether to send `config` again now, noting it as sent if so.
    ///
    /// `pending` says that the node never confirmed `config`, which was
    /// requested at `requested_at_ms`. A node that is off gets no repeats: at
    /// most one follows each sign of life.
    pub fn take_due(
        &mut self,
        config: &ReportingConfig,
        pending: bool,
        requested_at_ms: i64,
        now_ms: i64,
    ) -> bool {
        let Some(node) = self.nodes.get_mut(&config.node.0) else {
            return false;
        };
        let sent = node.sent.filter(|sent| sent.revision == config.revision);
        let repeats = sent.map_or(0, |sent| sent.count);
        let wanted = match node.applied {
            _ if pending => true,
            Applied::Yes => false,
            Applied::Unknown => repeats < UNKNOWN_BOOT_REPEATS,
            Applied::No => true,
        };
        let (last_at_ms, wait_ms) = sent.map_or((requested_at_ms, FIRST_WAIT_MS), |sent| {
            (sent.at_ms, sent.wait_ms)
        });
        // A clock that was set back must not hold the repeat.
        let waited = (0..wait_ms).contains(&now_ms.saturating_sub(last_at_ms));
        if !wanted || waited || node.heard_at_ms <= last_at_ms {
            return false;
        }
        node.sent = Some(Sent {
            revision: config.revision,
            at_ms: now_ms,
            wait_ms: sent.map_or(FIRST_WAIT_MS, |sent| (sent.wait_ms * 2).min(MAX_WAIT_MS)),
            count: repeats + 1,
        });
        true
    }
}

#[cfg(test)]
mod tests {
    use wire_protocol::RecordId;

    use super::*;

    const NODE: [u8; 16] = [2; 16];

    fn reading(prefix: u64, sequence: u64) -> Reading {
        Reading {
            node: NodeId(NODE),
            record: RecordId::from(RecordNumber { prefix, sequence }),
            temperature_centi_c: 2250,
        }
    }

    fn config(revision: u32) -> ReportingConfig {
        ReportingConfig {
            node: NodeId(NODE),
            revision: NonZeroU32::new(revision).expect("revision is positive"),
            interval_ms: NonZeroU32::new(200).expect("interval is positive"),
        }
    }

    /// Hears the node every second and returns when `config` was sent again.
    fn repeats(settings: &mut Settings, pending: bool, boot: u64, end_s: i64) -> Vec<i64> {
        (1..=end_s)
            .filter(|second| {
                let now = second * 1000;
                settings.heard(&reading(boot, *second as u64), now, now);
                settings.take_due(&config(1), pending, 0, now)
            })
            .collect()
    }

    #[test]
    fn pending_settings_are_sent_until_the_node_confirms_them() {
        let mut settings = Settings::default();
        assert_eq!(repeats(&mut settings, true, 1, 60), [5, 10, 20, 40]);
        settings.confirmed(NodeId(NODE), 60_000);
        assert!(!settings.take_due(&config(1), false, 0, 1_000_000));
    }

    #[test]
    fn a_restart_loses_the_settings_until_they_are_confirmed_again() {
        let mut settings = Settings::default();
        settings.heard(&reading(1, 1), 100_000, 100_000);
        settings.confirmed(NodeId(NODE), 100_000);
        assert!(!settings.is_lost(&NODE));

        settings.heard(&reading(2, 1), 120_000, 120_000);
        assert!(settings.is_lost(&NODE));
        assert!(settings.take_due(&config(1), false, 0, 120_100));
        assert!(!settings.take_due(&config(1), false, 0, 120_200));

        settings.confirmed(NodeId(NODE), 120_300);
        assert!(!settings.is_lost(&NODE));
    }

    #[test]
    fn a_confirmation_just_before_the_first_reading_of_a_boot_counts() {
        let mut settings = Settings::default();
        settings.heard(&reading(1, 1), 0, 0);
        settings.confirmed(NodeId(NODE), 60_000);
        settings.heard(&reading(2, 1), 60_500, 60_500);
        assert!(!settings.is_lost(&NODE));
        // The node may also have confirmed and then restarted.
        assert!(settings.take_due(&config(1), false, 0, 60_600));
    }

    #[test]
    fn a_late_reading_from_an_earlier_boot_is_not_a_restart() {
        let mut settings = Settings::default();
        settings.heard(&reading(2, 1), 5_000, 5_000);
        settings.confirmed(NodeId(NODE), 5_000);
        settings.heard(&reading(1, 90), 4_000, 5_100);
        assert!(!settings.is_lost(&NODE));
        settings.heard(&reading(2, 2), 6_000, 6_000);
        assert!(!settings.is_lost(&NODE));
    }

    #[test]
    fn a_node_that_was_running_first_gets_a_few_repeats() {
        let mut settings = Settings::default();
        assert_eq!(
            repeats(&mut settings, false, 1, 600).len(),
            UNKNOWN_BOOT_REPEATS as usize
        );
        assert!(!settings.is_lost(&NODE));
    }

    #[test]
    fn a_silent_node_gets_nothing_until_it_returns() {
        let mut settings = Settings::default();
        assert!(!settings.take_due(&config(1), true, 0, 60_000));
        settings.heard(&reading(1, 1), 60_000, 60_000);
        assert!(settings.take_due(&config(1), true, 0, 60_000));
        assert!(!settings.take_due(&config(1), true, 0, 90_000));
        settings.heard(&reading(1, 2), 91_000, 91_000);
        assert!(settings.take_due(&config(1), true, 0, 91_000));
    }

    #[test]
    fn new_settings_do_not_wait_for_the_old_ones() {
        let mut settings = Settings::default();
        repeats(&mut settings, true, 1, 200);
        settings.heard(&reading(1, 201), 206_000, 206_000);
        assert!(settings.take_due(&config(2), true, 201_000, 206_000));
    }

    #[test]
    fn limits_keep_a_node_reachable() {
        let check = |current, revision, interval| {
            check_limits(
                current,
                NonZeroU32::new(revision).expect("revision is positive"),
                NonZeroU32::new(interval).expect("interval is positive"),
            )
        };
        assert!(check(0, 1, MIN_INTERVAL_MS).is_ok());
        assert!(check(7, 7 + MAX_REVISION_STEP, MAX_INTERVAL_MS).is_ok());
        assert!(check(u32::MAX - 1, u32::MAX, 1000).is_ok());
        assert!(check(0, 1, MIN_INTERVAL_MS - 1).is_err());
        assert!(check(0, 1, MAX_INTERVAL_MS + 1).is_err());
        assert!(check(7, 8 + MAX_REVISION_STEP, 1000).is_err());
    }
}
