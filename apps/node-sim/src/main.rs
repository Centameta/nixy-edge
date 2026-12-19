//! Publishes a repeatable temperature sequence for the local fleet bench and
//! applies desired reporting-config revisions sent by the fleet server.

use std::{
    error::Error,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use wire_protocol::{Message, NodeId, Reading, RecordId, ReportingConfig, decode, encode};

const RECORD_PREFIX_ENV: &str = "NIXY_RECORD_PREFIX";
/// How long node-sim waits for an edge gateway subscriber at startup before
/// publishing anyway.
const SUBSCRIBER_WAIT: Duration = Duration::from_secs(3);
/// Zenoh key carrying desired `ReportingConfig` messages from the fleet server.
const CONFIG_KEY: &str = "bench/nodes/config";
/// Zenoh key carrying node-confirmed `AppliedConfig` messages back to the server.
const APPLIED_CONFIG_KEY: &str = "bench/nodes/config-applied";
/// Fixed identity of the simulated bench node.
const NODE_ID: NodeId = NodeId([1; 16]);

/// Builds a boot-scoped record ID: the prefix occupies the high 8 bytes and
/// the per-boot sequence occupies the low 8 bytes.
fn record_id(prefix: u64, sequence: u64) -> RecordId {
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&prefix.to_be_bytes());
    bytes[8..].copy_from_slice(&sequence.to_be_bytes());
    RecordId(bytes)
}

fn parse_prefix(value: &str) -> Result<u64, Box<dyn Error + Send + Sync>> {
    let value = value.trim();
    let parsed = match value.strip_prefix("0x") {
        Some(hex) => u64::from_str_radix(hex, 16),
        None => value.parse(),
    };
    parsed.map_err(|error| format!("invalid {RECORD_PREFIX_ENV} value {value:?}: {error}").into())
}

/// Uses a pinned prefix from `NIXY_RECORD_PREFIX` when set, otherwise derives
/// one from the process start time so each boot gets a disjoint ID space.
fn boot_prefix() -> Result<u64, Box<dyn Error + Send + Sync>> {
    match std::env::var(RECORD_PREFIX_ENV) {
        Ok(value) => parse_prefix(&value),
        Err(std::env::VarError::NotPresent) => {
            let elapsed = SystemTime::now().duration_since(UNIX_EPOCH)?;
            Ok(elapsed.as_micros() as u64)
        }
        Err(error) => Err(error.into()),
    }
}

/// Outcome of evaluating one desired reporting configuration against the
/// revision this node has already applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfigDecision {
    /// The desired config targets this node with a higher revision.
    Apply(ReportingConfig),
    /// The desired config targets a different node.
    IgnoreOtherNode,
    /// The desired revision is equal to or lower than the applied revision.
    RejectStale,
}

/// Decides whether a desired configuration should be applied.
///
/// `applied_revision` is the last confirmed revision for this node, or zero
/// before the first configuration is applied. Only a strictly higher revision
/// for the matching node is accepted, and the accepted config carries the new
/// reporting interval.
fn decide_config(node: NodeId, applied_revision: u32, desired: ReportingConfig) -> ConfigDecision {
    if desired.node != node {
        return ConfigDecision::IgnoreOtherNode;
    }
    if desired.revision.get() <= applied_revision {
        return ConfigDecision::RejectStale;
    }
    ConfigDecision::Apply(desired)
}

#[tokio::main(worker_threads = 1)]
async fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    let prefix = boot_prefix()?;
    let session = zenoh::open(zenoh::Config::from_env()?).await?;
    let config_subscriber = session.declare_subscriber(CONFIG_KEY).await?;
    let applied_publisher = session.declare_publisher(APPLIED_CONFIG_KEY).await?;
    eprintln!("Listening for reporting config on {CONFIG_KEY}");
    let publisher = session.declare_publisher("bench/nodes/telemetry").await?;
    if !publisher.matching_status().await?.matching() {
        eprintln!(
            "Waiting up to {} seconds for the edge gateway to subscribe",
            SUBSCRIBER_WAIT.as_secs()
        );
        let matching = publisher.matching_listener().await?;
        let ready = tokio::time::timeout(SUBSCRIBER_WAIT, async {
            loop {
                if matching.recv_async().await?.matching() {
                    return Ok::<(), Box<dyn Error + Send + Sync>>(());
                }
            }
        })
        .await;
        match ready {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return Err(error),
            Err(_) => eprintln!(
                "No edge gateway subscriber appeared within {} seconds; publishing anyway",
                SUBSCRIBER_WAIT.as_secs()
            ),
        }
    }
    eprintln!(
        "Publishing simulated STM32 readings once per second with record prefix {prefix:#018x}"
    );

    let mut cadence = tokio::time::interval(Duration::from_secs(1));
    cadence.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut applied_revision = 0_u32;
    let mut sequence = 1_u64;
    loop {
        tokio::select! {
            sample = config_subscriber.recv_async() => {
                let sample = sample?;
                match decode(&sample.payload().to_bytes()) {
                    Ok(Message::DesiredConfig(desired)) => {
                        match decide_config(NODE_ID, applied_revision, desired) {
                            ConfigDecision::Apply(config) => {
                                cadence = tokio::time::interval(Duration::from_millis(
                                    u64::from(config.interval_ms.get()),
                                ));
                                cadence.set_missed_tick_behavior(
                                    tokio::time::MissedTickBehavior::Delay,
                                );
                                applied_revision = config.revision.get();
                                let mut buffer = [0; 64];
                                let message = Message::AppliedConfig(config);
                                applied_publisher
                                    .put(encode(&message, &mut buffer)?)
                                    .await?;
                                eprintln!(
                                    "Applied reporting config revision {} with interval {} ms",
                                    config.revision, config.interval_ms
                                );
                            }
                            ConfigDecision::RejectStale => eprintln!(
                                "Rejected stale reporting config revision {} (applied revision {})",
                                desired.revision, applied_revision
                            ),
                            ConfigDecision::IgnoreOtherNode => {}
                        }
                    }
                    Ok(_) => eprintln!("Ignoring non-config message on {}", sample.key_expr()),
                    Err(error) => eprintln!(
                        "Ignoring invalid config on {}: {error}",
                        sample.key_expr()
                    ),
                }
            }
            _ = cadence.tick() => {
                let message = Message::Telemetry(Reading {
                    node: NODE_ID,
                    record: record_id(prefix, sequence),
                    temperature_centi_c: 2_000 + i16::try_from(sequence % 100)?,
                });
                let mut buffer = [0; 64];
                publisher.put(encode(&message, &mut buffer)?).await?;
                sequence += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::BTreeSet, num::NonZeroU32};

    fn config(node: [u8; 16], revision: u32, interval_ms: u32) -> ReportingConfig {
        ReportingConfig {
            node: NodeId(node),
            revision: NonZeroU32::new(revision).unwrap(),
            interval_ms: NonZeroU32::new(interval_ms).unwrap(),
        }
    }

    #[test]
    fn different_prefixes_produce_disjoint_record_ids() {
        let mut ids = BTreeSet::new();
        for sequence in 1..=256_u64 {
            for prefix in [7_u64, 8_u64] {
                assert!(
                    ids.insert(record_id(prefix, sequence).0),
                    "duplicate record id for prefix {prefix} sequence {sequence}"
                );
            }
        }
        assert_eq!(ids.len(), 512);
    }

    #[test]
    fn record_id_places_prefix_in_high_bytes_and_sequence_in_low_bytes() {
        let id = record_id(0x0102_0304_0506_0708_u64, 0x1112_1314_1516_1718_u64);
        assert_eq!(
            id.0,
            [
                1, 2, 3, 4, 5, 6, 7, 8, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18
            ]
        );
    }

    #[test]
    fn record_prefix_can_be_pinned() {
        assert_eq!(parse_prefix("0").unwrap(), 0);
        assert_eq!(parse_prefix("42").unwrap(), 42);
        assert_eq!(parse_prefix("0x2a").unwrap(), 42);
        assert!(parse_prefix("not-a-number").is_err());
    }

    #[test]
    fn first_config_revision_is_applied() {
        let desired = config([1; 16], 1, 1_000);
        assert_eq!(
            decide_config(NODE_ID, 0, desired),
            ConfigDecision::Apply(desired)
        );
    }

    #[test]
    fn higher_revision_is_applied() {
        let desired = config([1; 16], 4, 1_000);
        assert_eq!(
            decide_config(NODE_ID, 3, desired),
            ConfigDecision::Apply(desired)
        );
    }

    #[test]
    fn equal_and_lower_revisions_are_rejected() {
        let equal = config([1; 16], 3, 250);
        let lower = config([1; 16], 2, 250);
        assert_eq!(
            decide_config(NODE_ID, 3, equal),
            ConfigDecision::RejectStale
        );
        assert_eq!(
            decide_config(NODE_ID, 3, lower),
            ConfigDecision::RejectStale
        );
    }

    #[test]
    fn interval_change_is_carried_by_the_applied_config() {
        let desired = config([1; 16], 3, 250);
        let decision = decide_config(NODE_ID, 2, desired);
        let ConfigDecision::Apply(applied) = decision else {
            unreachable!("higher revision was not applied");
        };
        assert_eq!(applied, desired);
        assert_eq!(applied.interval_ms.get(), 250);
    }

    #[test]
    fn config_for_another_node_is_ignored() {
        let desired = config([9; 16], 1, 250);
        assert_eq!(
            decide_config(NODE_ID, 0, desired),
            ConfigDecision::IgnoreOtherNode
        );
    }
}
