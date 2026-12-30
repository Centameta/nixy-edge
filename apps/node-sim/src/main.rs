//! Publishes a repeatable temperature sequence for the local fleet bench and
//! applies desired reporting-config revisions sent by the fleet server.
//! With `--replay <dataset.jsonl>` it instead publishes each schema-1 dataset
//! row once as an ordinary v1 telemetry frame and exits.

use serde::Deserialize;
use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use wire_protocol::{Message, NodeId, Reading, RecordId, ReportingConfig, decode, encode};

const RECORD_PREFIX_ENV: &str = "NIXY_RECORD_PREFIX";
const NODE_ID_ENV: &str = "NIXY_NODE_ID";
const INTERVAL_MS_ENV: &str = "NIXY_INTERVAL_MS";
/// Dataset JSONL path to replay instead of publishing the built-in sequence.
const REPLAY_FLAG: &str = "--replay";
const REPLAY_INLINE_FLAG: &str = "--replay=";
/// Publish interval override in milliseconds.
const INTERVAL_MS_FLAG: &str = "--interval-ms";
const INTERVAL_MS_INLINE_FLAG: &str = "--interval-ms=";
/// Usage line shown for argument errors.
const USAGE: &str = "usage: node-sim [--replay <dataset.jsonl>] [--interval-ms <n>]";
/// How long node-sim waits for an edge gateway subscriber at startup before
/// publishing anyway.
const SUBSCRIBER_WAIT: Duration = Duration::from_secs(3);
/// Zenoh key carrying node telemetry frames to the edge gateway.
const TELEMETRY_KEY: &str = "bench/nodes/telemetry";
/// Zenoh key carrying desired `ReportingConfig` messages from the fleet server.
const CONFIG_KEY: &str = "bench/nodes/config";
/// Zenoh key carrying node-confirmed `AppliedConfig` messages back to the server.
const APPLIED_CONFIG_KEY: &str = "bench/nodes/config-applied";
/// Default identity of the simulated bench node (`NIXY_NODE_ID` unset).
const NODE_ID: NodeId = NodeId([1; 16]);
/// Default publish interval in milliseconds (`NIXY_INTERVAL_MS` unset).
const DEFAULT_INTERVAL_MS: u64 = 1_000;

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

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Parses a 32-hex-character node ID into its 16-byte wire representation.
fn parse_node_id(value: &str) -> Result<NodeId, String> {
    let value = value.trim();
    if value.len() != 32 {
        return Err(format!(
            "invalid {NODE_ID_ENV} value {value:?}: expected exactly 32 hex characters"
        ));
    }
    let mut bytes = [0_u8; 16];
    for (index, pair) in value.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        match (hex_nibble(pair[0]), hex_nibble(pair[1])) {
            (Some(high), Some(low)) => bytes[index] = (high << 4) | low,
            _ => {
                return Err(format!(
                    "invalid {NODE_ID_ENV} value {value:?}: expected only hex characters"
                ));
            }
        }
    }
    Ok(NodeId(bytes))
}

/// Parses a positive publish interval in milliseconds, naming the source
/// (`NIXY_INTERVAL_MS` or `--interval-ms`) in errors.
fn parse_positive_interval_ms(source: &str, value: &str) -> Result<u64, String> {
    let value = value.trim();
    let parsed: u64 = value
        .parse()
        .map_err(|_| format!("invalid {source} value {value:?}: expected a positive integer"))?;
    if parsed == 0 {
        return Err(format!(
            "invalid {source} value {value:?}: expected a positive integer"
        ));
    }
    Ok(parsed)
}

/// Parses a positive `NIXY_INTERVAL_MS` value in milliseconds.
fn parse_interval_ms(value: &str) -> Result<u64, String> {
    parse_positive_interval_ms(INTERVAL_MS_ENV, value)
}

fn interval_duration(interval_ms: u64) -> Duration {
    Duration::from_millis(interval_ms)
}

fn env_var(name: &str) -> Result<Option<String>, String> {
    match std::env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            Err(format!("invalid {name} value: not valid UTF-8"))
        }
    }
}

/// Resolves the node ID from an optional `NIXY_NODE_ID` value.
fn resolve_node_id(value: Option<&str>) -> Result<NodeId, String> {
    match value {
        Some(value) => parse_node_id(value),
        None => Ok(NODE_ID),
    }
}

/// Resolves the publish interval from an optional `NIXY_INTERVAL_MS` value.
fn resolve_interval_ms(value: Option<&str>) -> Result<u64, String> {
    match value {
        Some(value) => parse_interval_ms(value),
        None => Ok(DEFAULT_INTERVAL_MS),
    }
}

/// Resolves the publish interval: CLI `--interval-ms`, then `NIXY_INTERVAL_MS`,
/// then the 1000 ms default.
fn resolve_interval(cli_interval_ms: Option<u64>, env_value: Option<&str>) -> Result<u64, String> {
    match cli_interval_ms {
        Some(value) => Ok(value),
        None => resolve_interval_ms(env_value),
    }
}

/// Value-taking flags that also accept the inline `--flag=value` form.
const INLINE_FLAGS: [(&str, &str); 2] = [
    (REPLAY_INLINE_FLAG, REPLAY_FLAG),
    (INTERVAL_MS_INLINE_FLAG, INTERVAL_MS_FLAG),
];

/// Command-line options for node-sim.
#[derive(Debug, Default, PartialEq, Eq)]
struct Cli {
    /// Dataset JSONL path to replay instead of publishing the built-in sequence.
    replay: Option<PathBuf>,
    /// Publish interval override in milliseconds.
    interval_ms: Option<u64>,
}

/// Expands `--flag=value` forms for value-taking flags into two arguments.
fn normalize_args(args: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut normalized = Vec::new();
    for arg in args {
        let mut expanded = false;
        for (prefix, flag) in INLINE_FLAGS {
            if let Some(value) = arg.strip_prefix(prefix) {
                normalized.push(flag.to_string());
                normalized.push(value.to_string());
                expanded = true;
                break;
            }
        }
        if !expanded {
            normalized.push(arg);
        }
    }
    normalized
}

/// Parses node-sim command-line arguments (without the program name).
///
/// # Errors
///
/// Returns an actionable message for unknown arguments, missing or empty
/// values, and invalid intervals.
fn parse_cli(args: impl IntoIterator<Item = String>) -> Result<Cli, String> {
    let mut cli = Cli::default();
    let mut args = normalize_args(args).into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            REPLAY_FLAG => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("{REPLAY_FLAG} requires a dataset path; {USAGE}"))?;
                if value.is_empty() {
                    return Err(format!(
                        "{REPLAY_FLAG} requires a non-empty dataset path; {USAGE}"
                    ));
                }
                cli.replay = Some(PathBuf::from(value));
            }
            INTERVAL_MS_FLAG => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("{INTERVAL_MS_FLAG} requires a value; {USAGE}"))?;
                cli.interval_ms = Some(parse_positive_interval_ms(INTERVAL_MS_FLAG, &value)?);
            }
            other => return Err(format!("unknown argument {other:?}; {USAGE}")),
        }
    }
    Ok(cli)
}

/// Label of a schema-1 dataset row (`docs/m5-scale-analytics.md` §4.2.1).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Label {
    /// Normal baseline reading.
    Normal,
    /// Anomalous reading.
    Anomaly,
    /// Unlabeled reading.
    Unlabeled,
}

/// Provenance of a schema-1 dataset row.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Source {
    /// Deterministic synthetic fixture row.
    Synthetic,
    /// Row exported from recorded telemetry.
    Recorded,
}

/// One schema-1 dataset row. Replay publishes only `node`, `record`, and
/// `temperature_centi_c`; the other fields are validated for schema 1 but not
/// published.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplayRow {
    /// 32 lowercase hex characters (16-byte node ID).
    node: String,
    /// 32 lowercase hex characters (16-byte record ID).
    record: String,
    /// Unix milliseconds; validated but not published.
    #[serde(rename = "received_at_ms")]
    _received_at_ms: i64,
    /// Temperature in hundredths of a degree Celsius.
    temperature_centi_c: i16,
    /// Ground-truth label; validated but not published.
    #[serde(rename = "label")]
    _label: Label,
    /// Data provenance; validated but not published.
    #[serde(rename = "source")]
    _source: Source,
}

/// Parses a 32-character lowercase hex string into 16 bytes.
fn parse_dataset_hex_16(value: &str) -> Result<[u8; 16], String> {
    if value.len() != 32 {
        return Err(format!(
            "{value:?} must be 32 lowercase hex characters (got {} characters)",
            value.len()
        ));
    }
    if !value
        .bytes()
        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(format!(
            "{value:?} must contain only lowercase hex characters"
        ));
    }
    let mut bytes = [0_u8; 16];
    for (index, pair) in value.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let high = hex_nibble(pair[0]).ok_or_else(|| format!("{value:?} is not hex"))?;
        let low = hex_nibble(pair[1]).ok_or_else(|| format!("{value:?} is not hex"))?;
        bytes[index] = (high << 4) | low;
    }
    Ok(bytes)
}

/// Parses and validates replay dataset JSONL bytes into telemetry readings.
///
/// Rows follow dataset schema 1 (§4.2.1): all six fields are required and
/// validated; only `node`, `record`, and `temperature_centi_c` are published.
/// Rows are replayed in file order.
///
/// # Errors
///
/// Returns a message naming the offending line and reason.
fn parse_replay_dataset(bytes: &[u8]) -> Result<Vec<Reading>, String> {
    let text = std::str::from_utf8(bytes)
        .map_err(|error| format!("replay dataset is not UTF-8: {error}"))?;
    if text.trim().is_empty() {
        return Err("replay dataset is empty".to_string());
    }
    let mut readings = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line_number = index + 1;
        if line.trim().is_empty() {
            return Err(format!("replay dataset line {line_number}: empty line"));
        }
        let row: ReplayRow = serde_json::from_str(line)
            .map_err(|error| format!("replay dataset line {line_number}: {error}"))?;
        let node = parse_dataset_hex_16(&row.node)
            .map_err(|error| format!("replay dataset line {line_number}: node {error}"))?;
        let record = parse_dataset_hex_16(&row.record)
            .map_err(|error| format!("replay dataset line {line_number}: record {error}"))?;
        readings.push(Reading {
            node: NodeId(node),
            record: RecordId(record),
            temperature_centi_c: row.temperature_centi_c,
        });
    }
    Ok(readings)
}

/// Reads and validates a replay dataset file.
///
/// # Errors
///
/// Returns a message when the file cannot be read or fails validation.
fn read_replay_dataset(path: &Path) -> Result<Vec<Reading>, String> {
    let bytes = fs::read(path)
        .map_err(|error| format!("failed to read replay dataset {}: {error}", path.display()))?;
    parse_replay_dataset(&bytes)
        .map_err(|error| format!("replay dataset {}: {error}", path.display()))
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

/// Waits up to [`SUBSCRIBER_WAIT`] for an edge gateway subscriber before
/// publishing anyway.
async fn wait_for_subscriber(
    publisher: &zenoh::pubsub::Publisher<'_>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if publisher.matching_status().await?.matching() {
        return Ok(());
    }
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
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(error),
        Err(_) => {
            eprintln!(
                "No edge gateway subscriber appeared within {} seconds; publishing anyway",
                SUBSCRIBER_WAIT.as_secs()
            );
            Ok(())
        }
    }
}

/// Publishes each replay dataset row as an ordinary v1 telemetry frame at the
/// requested cadence, closes the session, logs `Replayed N readings`, and
/// returns.
async fn replay_dataset(path: &Path, interval_ms: u64) -> Result<(), Box<dyn Error + Send + Sync>> {
    let readings = read_replay_dataset(path)?;
    let session = zenoh::open(zenoh::Config::from_env()?).await?;
    let publisher = session.declare_publisher(TELEMETRY_KEY).await?;
    wait_for_subscriber(&publisher).await?;
    eprintln!(
        "Replaying {} readings from {} every {interval_ms} ms",
        readings.len(),
        path.display()
    );
    let mut cadence = tokio::time::interval(interval_duration(interval_ms));
    cadence.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    for reading in &readings {
        cadence.tick().await;
        let message = Message::Telemetry(*reading);
        let mut buffer = [0; 64];
        publisher.put(encode(&message, &mut buffer)?).await?;
    }
    session.close().await?;
    eprintln!("Replayed {} readings", readings.len());
    Ok(())
}

#[tokio::main(worker_threads = 1)]
async fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    let cli = parse_cli(std::env::args().skip(1))?;
    if let Some(path) = cli.replay.as_deref() {
        let interval_ms = resolve_interval(cli.interval_ms, env_var(INTERVAL_MS_ENV)?.as_deref())?;
        return replay_dataset(path, interval_ms).await;
    }
    let prefix = boot_prefix()?;
    let node_id = resolve_node_id(env_var(NODE_ID_ENV)?.as_deref())?;
    let interval_ms = resolve_interval(cli.interval_ms, env_var(INTERVAL_MS_ENV)?.as_deref())?;
    let session = zenoh::open(zenoh::Config::from_env()?).await?;
    let config_subscriber = session.declare_subscriber(CONFIG_KEY).await?;
    let applied_publisher = session.declare_publisher(APPLIED_CONFIG_KEY).await?;
    eprintln!("Listening for reporting config on {CONFIG_KEY}");
    let publisher = session.declare_publisher(TELEMETRY_KEY).await?;
    wait_for_subscriber(&publisher).await?;
    eprintln!(
        "Publishing simulated STM32 readings every {interval_ms} ms for node {node_id:?} with record prefix {prefix:#018x}"
    );

    let mut cadence = tokio::time::interval(interval_duration(interval_ms));
    cadence.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut applied_revision = 0_u32;
    let mut sequence = 1_u64;
    loop {
        tokio::select! {
            sample = config_subscriber.recv_async() => {
                let sample = sample?;
                match decode(&sample.payload().to_bytes()) {
                    Ok(Message::DesiredConfig(desired)) => {
                        match decide_config(node_id, applied_revision, desired) {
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
                    node: node_id,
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
    fn node_id_defaults_when_unset() {
        assert_eq!(resolve_node_id(None).unwrap(), NODE_ID);
        assert_eq!(NODE_ID.0, [1; 16]);
    }

    #[test]
    fn node_id_can_be_overridden() {
        let parsed = resolve_node_id(Some("000102030405060708090a0b0c0d0e0f")).unwrap();
        assert_eq!(
            parsed.0,
            [
                0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f
            ]
        );
        let upper = parse_node_id("AABBCCDDEEFF00112233445566778899").unwrap();
        assert_eq!(
            upper.0,
            [
                0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff, 0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77,
                0x88, 0x99
            ]
        );
    }

    #[test]
    fn invalid_node_ids_are_rejected() {
        for value in [
            "",
            "0101",
            "010101010101010101010101010101",
            "0101010101010101010101010101010101",
            "0101010101010101010101010101010g",
            "0101010101010101010101010101010z",
        ] {
            let error = parse_node_id(value).unwrap_err();
            assert!(
                error.contains(NODE_ID_ENV),
                "error for {value:?} did not name {NODE_ID_ENV}: {error}"
            );
        }
        assert!(resolve_node_id(Some("not-hex")).is_err());
    }

    #[test]
    fn interval_defaults_when_unset() {
        assert_eq!(resolve_interval_ms(None).unwrap(), 1_000);
        assert_eq!(DEFAULT_INTERVAL_MS, 1_000);
    }

    #[test]
    fn interval_can_be_overridden() {
        assert_eq!(resolve_interval_ms(Some("250")).unwrap(), 250);
        assert_eq!(parse_interval_ms(" 750 ").unwrap(), 750);
    }

    #[test]
    fn invalid_intervals_are_rejected() {
        for value in ["", "0", "abc", "-5", "1.5", "10ms"] {
            let error = parse_interval_ms(value).unwrap_err();
            assert!(
                error.contains(INTERVAL_MS_ENV),
                "error for {value:?} did not name {INTERVAL_MS_ENV}: {error}"
            );
        }
    }

    #[test]
    fn interval_ms_converts_to_duration() {
        assert_eq!(interval_duration(1_000), Duration::from_secs(1));
        assert_eq!(interval_duration(250), Duration::from_millis(250));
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

    const REPLAY_ROW: &str = r#"{"node":"02020202020202020202020202020202","record":"00000000000000060000000000000001","received_at_ms":1798600000000,"temperature_centi_c":2150,"label":"normal","source":"synthetic"}"#;

    #[test]
    fn replay_dataset_selects_node_record_and_temperature() {
        let readings = parse_replay_dataset(REPLAY_ROW.as_bytes()).unwrap();
        assert_eq!(
            readings,
            vec![Reading {
                node: NodeId([2; 16]),
                record: RecordId([0, 0, 0, 0, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0, 1]),
                temperature_centi_c: 2150,
            }]
        );
    }

    #[test]
    fn replay_dataset_ignores_label_source_and_received_at_ms() {
        let anomaly = REPLAY_ROW
            .replace("\"label\":\"normal\"", "\"label\":\"anomaly\"")
            .replace("\"source\":\"synthetic\"", "\"source\":\"recorded\"")
            .replace("1798600000000", "1798600099999");
        let readings =
            parse_replay_dataset(format!("{REPLAY_ROW}\n{anomaly}\n").as_bytes()).unwrap();
        assert_eq!(readings.len(), 2);
        assert_eq!(readings[0], readings[1]);
    }

    #[test]
    fn replay_dataset_accepts_all_schema_one_labels_and_sources() {
        for label in ["normal", "anomaly", "unlabeled"] {
            for source in ["synthetic", "recorded"] {
                let row = REPLAY_ROW
                    .replace("\"normal\"", &format!("\"{label}\""))
                    .replace("\"synthetic\"", &format!("\"{source}\""));
                let readings = parse_replay_dataset(row.as_bytes()).unwrap();
                assert_eq!(readings.len(), 1, "label {label} source {source}");
            }
        }
    }

    #[test]
    fn replay_dataset_rejects_invalid_rows() {
        let cases = [
            ("bad json", REPLAY_ROW.trim_end_matches('}').to_string()),
            (
                "unknown field",
                REPLAY_ROW.replace(
                    "\"source\":\"synthetic\"",
                    "\"source\":\"synthetic\",\"extra\":1",
                ),
            ),
            (
                "unknown label",
                REPLAY_ROW.replace("\"normal\"", "\"weird\""),
            ),
            (
                "unknown source",
                REPLAY_ROW.replace("\"synthetic\"", "\"field\""),
            ),
            (
                "uppercase node",
                REPLAY_ROW.replace(
                    "02020202020202020202020202020202",
                    "0202020202020202020202020202020A",
                ),
            ),
            (
                "short node",
                REPLAY_ROW.replace("02020202020202020202020202020202", "0202"),
            ),
            (
                "non-hex record",
                REPLAY_ROW.replace(
                    "00000000000000060000000000000001",
                    "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
                ),
            ),
            (
                "float temperature",
                REPLAY_ROW.replace(
                    "\"temperature_centi_c\":2150",
                    "\"temperature_centi_c\":2150.5",
                ),
            ),
            (
                "out-of-range temperature",
                REPLAY_ROW.replace(
                    "\"temperature_centi_c\":2150",
                    "\"temperature_centi_c\":40000",
                ),
            ),
            (
                "missing field",
                REPLAY_ROW.replace(",\"source\":\"synthetic\"", ""),
            ),
        ];
        for (name, row) in cases {
            let error = parse_replay_dataset(row.as_bytes()).unwrap_err();
            assert!(
                error.contains("replay dataset line 1"),
                "{name} error did not name the line: {error}"
            );
        }
    }

    #[test]
    fn replay_dataset_rejects_empty_and_blank_lines() {
        assert_eq!(
            parse_replay_dataset(b"").unwrap_err(),
            "replay dataset is empty"
        );
        assert_eq!(
            parse_replay_dataset(b"  \n\n").unwrap_err(),
            "replay dataset is empty"
        );
        let with_blank = format!("{REPLAY_ROW}\n\n{REPLAY_ROW}\n");
        assert_eq!(
            parse_replay_dataset(with_blank.as_bytes()).unwrap_err(),
            "replay dataset line 2: empty line"
        );
        let second_bad = format!("{REPLAY_ROW}\nnot json\n");
        let error = parse_replay_dataset(second_bad.as_bytes()).unwrap_err();
        assert!(error.starts_with("replay dataset line 2: "), "{error}");
        let invalid_utf8 = parse_replay_dataset(&[0xff, 0xfe]).unwrap_err();
        assert!(invalid_utf8.contains("UTF-8"), "{invalid_utf8}");
    }

    #[test]
    fn cli_defaults_without_arguments() {
        let cli = parse_cli(Vec::<String>::new()).unwrap();
        assert_eq!(cli, Cli::default());
        assert_eq!(cli.replay, None);
        assert_eq!(cli.interval_ms, None);
    }

    #[test]
    fn cli_parses_replay_and_interval_flags() {
        let cli = parse_cli(
            ["--replay", "dataset.jsonl", "--interval-ms", "20"]
                .into_iter()
                .map(String::from),
        )
        .unwrap();
        assert_eq!(cli.replay, Some(PathBuf::from("dataset.jsonl")));
        assert_eq!(cli.interval_ms, Some(20));
        let inline = parse_cli(
            ["--replay=dataset.jsonl", "--interval-ms=250"]
                .into_iter()
                .map(String::from),
        )
        .unwrap();
        assert_eq!(inline.replay, Some(PathBuf::from("dataset.jsonl")));
        assert_eq!(inline.interval_ms, Some(250));
    }

    #[test]
    fn cli_rejects_unknown_arguments_and_invalid_values() {
        for args in [
            vec!["--nope"],
            vec!["positional"],
            vec!["--replay"],
            vec!["--replay="],
            vec!["--interval-ms"],
            vec!["--interval-ms", "0"],
            vec!["--interval-ms=abc"],
            vec!["--interval-ms", "-5"],
        ] {
            let error = parse_cli(args.iter().map(|arg| (*arg).to_string())).unwrap_err();
            assert!(!error.is_empty(), "args {args:?} were accepted");
        }
        let error = parse_cli(["--interval-ms", "0"].into_iter().map(String::from)).unwrap_err();
        assert!(
            error.contains(INTERVAL_MS_FLAG),
            "error did not name {INTERVAL_MS_FLAG}: {error}"
        );
    }

    #[test]
    fn cli_interval_overrides_env_and_default() {
        assert_eq!(resolve_interval(Some(20), Some("250")).unwrap(), 20);
        assert_eq!(resolve_interval(None, Some("250")).unwrap(), 250);
        assert_eq!(resolve_interval(None, None).unwrap(), 1_000);
        assert!(resolve_interval(None, Some("0")).is_err());
    }

    #[test]
    fn advisory_replay_fixture_parses() {
        let readings = parse_replay_dataset(include_bytes!(
            "../../../bench/fixtures/analytics/advisory-replay-v1.jsonl"
        ))
        .unwrap();
        assert_eq!(readings.len(), 44);
        let nodes: BTreeSet<[u8; 16]> = readings.iter().map(|reading| reading.node.0).collect();
        assert_eq!(nodes.len(), 2);
        assert!(nodes.contains(&[2; 16]));
        assert!(nodes.contains(&[3; 16]));
        assert_eq!(readings[0].temperature_centi_c, 2150);
        assert_eq!(readings[43].temperature_centi_c, 2400);
    }
}
