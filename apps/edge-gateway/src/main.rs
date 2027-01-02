//! Relays node telemetry through a durable Turso spool and deletes each record
//! only after the fleet server acknowledges its durable commit.
//!
//! With `--spool-batch-max` above 1 it sends up to that many stored frames for
//! the oldest row's node concatenated in one query and deletes every row listed
//! in the matching version-2 acknowledgment.
//!
//! An optional UART field link (`--field-link`) reads framed node lines from a
//! character device or FIFO into the same spool path and bridges desired and
//! applied reporting configuration between Zenoh and the field link.

mod field_link;
mod spool;

use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use field_link::{FieldLinkPaths, Inbound};
use spool::{CommitOutcome, EvictionReason, Spool, SpoolError, SpoolRow};
use tokio::sync::mpsc;
use wire_protocol::{
    AckRecords, MAX_ACK_RECORDS, Message, NodeId, RecordId, ReportingConfig, decode, decode_v2,
    encode,
};

/// Zenoh key carrying telemetry samples from nodes.
const NODE_TELEMETRY_KEY: &str = "bench/nodes/telemetry";
/// Zenoh key carrying telemetry queries from the gateway and ack replies from
/// the fleet server.
const TELEMETRY_KEY: &str = "bench/gateway/telemetry";
/// Zenoh key carrying desired reporting configuration from the fleet server.
const CONFIG_KEY: &str = "bench/nodes/config";
/// Zenoh key carrying node-confirmed applied configuration to the fleet server.
const APPLIED_CONFIG_KEY: &str = "bench/nodes/config-applied";

/// Default spool file when neither `--spool` nor `NIXY_SPOOL_PATH` is set.
const DEFAULT_SPOOL_PATH: &str = "nixy-gateway-spool.db";
/// Default spool row cap when neither `--spool-max-rows` nor
/// `NIXY_SPOOL_MAX_ROWS` is set.
const DEFAULT_SPOOL_MAX_ROWS: usize = 10_000;
/// Default spool payload-byte cap (16 MiB) when neither `--spool-max-bytes`
/// nor `NIXY_SPOOL_MAX_BYTES` is set.
const DEFAULT_SPOOL_MAX_BYTES: usize = 16 * 1024 * 1024;
/// Default maximum records per query when neither `--spool-batch-max` nor
/// `NIXY_SPOOL_BATCH_MAX` is set.
const DEFAULT_SPOOL_BATCH_MAX: usize = 1;
const SPOOL_FLAG: &str = "--spool";
const SPOOL_INLINE_FLAG: &str = "--spool=";
const SPOOL_PATH_ENV: &str = "NIXY_SPOOL_PATH";
const SPOOL_MAX_ROWS_FLAG: &str = "--spool-max-rows";
const SPOOL_MAX_ROWS_INLINE_FLAG: &str = "--spool-max-rows=";
const SPOOL_MAX_ROWS_ENV: &str = "NIXY_SPOOL_MAX_ROWS";
const SPOOL_MAX_BYTES_FLAG: &str = "--spool-max-bytes";
const SPOOL_MAX_BYTES_INLINE_FLAG: &str = "--spool-max-bytes=";
const SPOOL_MAX_BYTES_ENV: &str = "NIXY_SPOOL_MAX_BYTES";
const SPOOL_BATCH_MAX_FLAG: &str = "--spool-batch-max";
const SPOOL_BATCH_MAX_INLINE_FLAG: &str = "--spool-batch-max=";
const SPOOL_BATCH_MAX_ENV: &str = "NIXY_SPOOL_BATCH_MAX";
const FIELD_LINK_FLAG: &str = "--field-link";
const FIELD_LINK_INLINE_FLAG: &str = "--field-link=";
const FIELD_LINK_ENV: &str = "NIXY_FIELD_LINK";
const FIELD_LINK_OUT_FLAG: &str = "--field-link-out";
const FIELD_LINK_OUT_INLINE_FLAG: &str = "--field-link-out=";
const FIELD_LINK_OUT_ENV: &str = "NIXY_FIELD_LINK_OUT";

/// Timeout for one telemetry query/reply round trip.
const QUERY_TIMEOUT: Duration = Duration::from_secs(2);
/// First retry backoff after an unacknowledged row.
const INITIAL_BACKOFF: Duration = Duration::from_millis(500);
/// Maximum retry backoff.
const MAX_BACKOFF: Duration = Duration::from_millis(5_000);
/// Minimum interval between `Uplink unavailable` log lines.
const UNAVAILABLE_LOG_INTERVAL: Duration = Duration::from_secs(1);
/// Startup compaction slack: the spool is compacted when the file length
/// exceeds `4 * live_payload_bytes + COMPACT_SLACK_BYTES`.
const COMPACT_SLACK_BYTES: u64 = 65_536;

/// Sink for gateway log lines; production writes each line to stderr.
type Logger = Arc<dyn Fn(&str) + Send + Sync>;

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

/// Formats a 16-byte identifier as 32 lowercase hex characters.
fn encode_hex(bytes: &[u8; 16]) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(32);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[derive(Debug, PartialEq, Eq)]
struct Config {
    spool_path: PathBuf,
    spool_max_rows: usize,
    spool_max_bytes: usize,
    spool_batch_max: usize,
    field_link: Option<FieldLinkPaths>,
}

#[derive(Default)]
struct ParsedArgs {
    spool_path: Option<PathBuf>,
    spool_max_rows: Option<usize>,
    spool_max_bytes: Option<usize>,
    spool_batch_max: Option<usize>,
    field_link: Option<PathBuf>,
    field_link_out: Option<PathBuf>,
}

fn parse_config(
    args: impl IntoIterator<Item = String>,
    env_spool_path: Option<String>,
    env_spool_max_rows: Option<String>,
    env_spool_max_bytes: Option<String>,
    env_field_link: Option<String>,
    env_field_link_out: Option<String>,
    env_spool_batch_max: Option<String>,
) -> Result<Config, String> {
    let parsed = parse_args(args)?;
    let spool_path = parsed
        .spool_path
        .or_else(|| non_empty_env_path(env_spool_path))
        .unwrap_or_else(|| PathBuf::from(DEFAULT_SPOOL_PATH));
    let spool_max_rows = resolve_limit(
        parsed.spool_max_rows,
        env_spool_max_rows,
        SPOOL_MAX_ROWS_ENV,
        parse_max_rows,
        DEFAULT_SPOOL_MAX_ROWS,
    )?;
    let spool_max_bytes = resolve_limit(
        parsed.spool_max_bytes,
        env_spool_max_bytes,
        SPOOL_MAX_BYTES_ENV,
        parse_max_bytes,
        DEFAULT_SPOOL_MAX_BYTES,
    )?;
    let spool_batch_max = resolve_limit(
        parsed.spool_batch_max,
        env_spool_batch_max,
        SPOOL_BATCH_MAX_ENV,
        parse_batch_max,
        DEFAULT_SPOOL_BATCH_MAX,
    )?;
    let field_link = resolve_field_link(
        parsed.field_link,
        parsed.field_link_out,
        env_field_link,
        env_field_link_out,
    )?;
    Ok(Config {
        spool_path,
        spool_max_rows,
        spool_max_bytes,
        spool_batch_max,
        field_link,
    })
}

fn parse_args(args: impl IntoIterator<Item = String>) -> Result<ParsedArgs, String> {
    let mut parsed = ParsedArgs::default();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        parse_arg(&arg, &mut args, &mut parsed)?;
    }
    Ok(parsed)
}

fn parse_arg(
    arg: &str,
    args: &mut impl Iterator<Item = String>,
    parsed: &mut ParsedArgs,
) -> Result<(), String> {
    if arg == SPOOL_FLAG {
        let value = next_value(args, SPOOL_FLAG, "a spool path")?;
        parsed.spool_path = Some(non_empty_path(&value, SPOOL_FLAG, "spool path")?);
    } else if let Some(value) = arg.strip_prefix(SPOOL_INLINE_FLAG) {
        parsed.spool_path = Some(non_empty_path(value, SPOOL_FLAG, "spool path")?);
    } else if arg == SPOOL_MAX_ROWS_FLAG {
        let value = next_value(args, SPOOL_MAX_ROWS_FLAG, "a row count")?;
        parsed.spool_max_rows = Some(parse_max_rows(&value, SPOOL_MAX_ROWS_FLAG)?);
    } else if let Some(value) = arg.strip_prefix(SPOOL_MAX_ROWS_INLINE_FLAG) {
        parsed.spool_max_rows = Some(parse_max_rows(value, SPOOL_MAX_ROWS_FLAG)?);
    } else if arg == SPOOL_MAX_BYTES_FLAG {
        let value = next_value(args, SPOOL_MAX_BYTES_FLAG, "a byte count")?;
        parsed.spool_max_bytes = Some(parse_max_bytes(&value, SPOOL_MAX_BYTES_FLAG)?);
    } else if let Some(value) = arg.strip_prefix(SPOOL_MAX_BYTES_INLINE_FLAG) {
        parsed.spool_max_bytes = Some(parse_max_bytes(value, SPOOL_MAX_BYTES_FLAG)?);
    } else if arg == SPOOL_BATCH_MAX_FLAG {
        let value = next_value(args, SPOOL_BATCH_MAX_FLAG, "a batch size")?;
        parsed.spool_batch_max = Some(parse_batch_max(&value, SPOOL_BATCH_MAX_FLAG)?);
    } else if let Some(value) = arg.strip_prefix(SPOOL_BATCH_MAX_INLINE_FLAG) {
        parsed.spool_batch_max = Some(parse_batch_max(value, SPOOL_BATCH_MAX_FLAG)?);
    } else if arg == FIELD_LINK_FLAG {
        let value = next_value(args, FIELD_LINK_FLAG, "a field-link path")?;
        parsed.field_link = Some(non_empty_path(&value, FIELD_LINK_FLAG, "field-link path")?);
    } else if let Some(value) = arg.strip_prefix(FIELD_LINK_INLINE_FLAG) {
        parsed.field_link = Some(non_empty_path(value, FIELD_LINK_FLAG, "field-link path")?);
    } else if arg == FIELD_LINK_OUT_FLAG {
        let value = next_value(args, FIELD_LINK_OUT_FLAG, "a field-link output path")?;
        parsed.field_link_out = Some(non_empty_path(
            &value,
            FIELD_LINK_OUT_FLAG,
            "field-link output path",
        )?);
    } else if let Some(value) = arg.strip_prefix(FIELD_LINK_OUT_INLINE_FLAG) {
        parsed.field_link_out = Some(non_empty_path(
            value,
            FIELD_LINK_OUT_FLAG,
            "field-link output path",
        )?);
    } else if arg.starts_with('-') {
        return Err(format!("unknown edge-gateway option: {arg}"));
    } else {
        return Err(format!("unexpected edge-gateway argument: {arg}"));
    }
    Ok(())
}

fn next_value(
    args: &mut impl Iterator<Item = String>,
    flag: &str,
    description: &str,
) -> Result<String, String> {
    args.next()
        .ok_or_else(|| format!("{flag} requires {description}"))
}

fn non_empty_path(value: &str, flag: &str, description: &str) -> Result<PathBuf, String> {
    if value.is_empty() {
        return Err(format!("{flag} requires a non-empty {description}"));
    }
    Ok(PathBuf::from(value))
}

fn non_empty_env_path(value: Option<String>) -> Option<PathBuf> {
    value.filter(|path| !path.is_empty()).map(PathBuf::from)
}

fn resolve_limit<T: Copy>(
    value: Option<T>,
    env: Option<String>,
    source: &str,
    parse: fn(&str, &str) -> Result<T, String>,
    default: T,
) -> Result<T, String> {
    match value {
        Some(value) => Ok(value),
        None => match env.filter(|value| !value.is_empty()) {
            Some(value) => parse(&value, source),
            None => Ok(default),
        },
    }
}

fn resolve_field_link(
    input: Option<PathBuf>,
    output: Option<PathBuf>,
    env_input: Option<String>,
    env_output: Option<String>,
) -> Result<Option<FieldLinkPaths>, String> {
    let input = input.or_else(|| non_empty_env_path(env_input));
    let output = output.or_else(|| non_empty_env_path(env_output));
    match input {
        Some(input) => Ok(Some(FieldLinkPaths {
            output: output.unwrap_or_else(|| input.clone()),
            input,
        })),
        None => {
            if output.is_some() {
                return Err(format!(
                    "{FIELD_LINK_OUT_FLAG} requires {FIELD_LINK_FLAG} (or {FIELD_LINK_ENV})"
                ));
            }
            Ok(None)
        }
    }
}

fn parse_max_rows(value: &str, source: &str) -> Result<usize, String> {
    let rows = value
        .parse::<usize>()
        .map_err(|error| format!("invalid {source} value {value:?}: {error}"))?;
    if rows == 0 {
        return Err(format!("{source} requires a row count greater than zero"));
    }
    Ok(rows)
}

fn parse_max_bytes(value: &str, source: &str) -> Result<usize, String> {
    let bytes = value
        .parse::<usize>()
        .map_err(|error| format!("invalid {source} value {value:?}: {error}"))?;
    if bytes == 0 {
        return Err(format!("{source} requires a byte count greater than zero"));
    }
    Ok(bytes)
}

fn parse_batch_max(value: &str, source: &str) -> Result<usize, String> {
    let batch = value
        .parse::<usize>()
        .map_err(|error| format!("invalid {source} value {value:?}: {error}"))?;
    if !(1..=MAX_ACK_RECORDS).contains(&batch) {
        return Err(format!(
            "{source} requires a batch size between 1 and {MAX_ACK_RECORDS}, got {batch}"
        ));
    }
    Ok(batch)
}

/// One reply received for a telemetry query.
#[derive(Debug, Clone, PartialEq, Eq)]
enum UplinkReply {
    /// The server replied with these bytes on the telemetry key.
    Payload(Vec<u8>),
    /// The server replied with `reply_err`.
    Error,
}

/// Replies collected for one telemetry query.
#[derive(Debug, Clone, PartialEq, Eq)]
enum QueryResult {
    /// The query completed and yielded these replies (possibly none).
    Replies(Vec<UplinkReply>),
    /// The query could not be issued.
    Failed,
}

/// Transport used by the gateway state machine to send a stored frame or a
/// concatenated same-node batch of frames.
trait Uplink {
    /// Sends `payload` on the telemetry key and collects the replies.
    ///
    /// `received_at_ms` says when the gateway received each frame in the
    /// payload, in the same order.
    async fn query(&self, payload: &[u8], received_at_ms: &[i64]) -> QueryResult;
}

/// Outcome of one delivery attempt for the lowest-`seq` pending row or
/// same-node batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Delivery {
    /// The spool has no pending rows.
    Idle,
    /// A matching acknowledgment arrived and the selected row or batch was
    /// deleted.
    Acked,
    /// No matching acknowledgment arrived; the selected rows stay pending and
    /// the next attempt waits `retry_in`.
    Unacked { retry_in: Duration },
}

/// Exponential retry backoff capped at [`MAX_BACKOFF`].
struct Backoff {
    next: Duration,
}

impl Backoff {
    fn new() -> Self {
        Self {
            next: INITIAL_BACKOFF,
        }
    }

    fn current(&self) -> Duration {
        self.next
    }

    fn advance(&mut self) {
        self.next = (self.next * 2).min(MAX_BACKOFF);
    }

    fn reset(&mut self) {
        self.next = INITIAL_BACKOFF;
    }
}

/// State machine that owns the spool and the retry backoff.
struct Gateway {
    spool: Spool,
    log: Logger,
    batch_max: usize,
    backoff: Backoff,
    last_unavailable_log: Option<Instant>,
}

impl Gateway {
    fn new(spool: Spool, log: Logger, batch_max: usize) -> Self {
        Self {
            spool,
            log,
            batch_max,
            backoff: Backoff::new(),
            last_unavailable_log: None,
        }
    }

    fn log(&self, line: &str) {
        (self.log)(line);
    }

    /// Decodes a node frame, commits it to the spool, and logs the outcome.
    async fn spool_frame(&mut self, frame: &[u8]) -> Result<(), SpoolError> {
        self.spool_frame_at(frame, now_unix_ms()).await
    }

    /// Decodes a node frame received at `received_at_ms`, commits it to the
    /// spool, and logs the outcome.
    async fn spool_frame_at(
        &mut self,
        frame: &[u8],
        received_at_ms: i64,
    ) -> Result<(), SpoolError> {
        match decode(frame) {
            Ok(Message::Telemetry(reading)) => {
                let committed_at_ms = now_unix_ms();
                let outcome = self
                    .spool
                    .commit(
                        &reading.node.0,
                        &reading.record.0,
                        frame,
                        received_at_ms,
                        committed_at_ms,
                    )
                    .await?;
                match outcome {
                    CommitOutcome::Stored { evicted } => {
                        self.log(&format!(
                            "Spooled node={} record={}",
                            encode_hex(&reading.node.0),
                            encode_hex(&reading.record.0),
                        ));
                        for row in evicted {
                            let cap = match row.reason {
                                EvictionReason::MaxRows => {
                                    format!("spool max_rows={}", self.spool.max_rows())
                                }
                                EvictionReason::MaxBytes => {
                                    format!("spool max_bytes={}", self.spool.max_bytes())
                                }
                            };
                            self.log(&format!(
                                "Evicted oldest node={} record={} ({cap})",
                                encode_hex(&row.node_id),
                                encode_hex(&row.record_id),
                            ));
                        }
                    }
                    CommitOutcome::Duplicate => {
                        self.log(&format!(
                            "Duplicate node={} record={} ignored",
                            encode_hex(&reading.node.0),
                            encode_hex(&reading.record.0),
                        ));
                    }
                    CommitOutcome::Rejected {
                        payload_bytes,
                        max_bytes,
                    } => {
                        self.log(&format!(
                            "Spool rejected node={} record={}: payload {payload_bytes} bytes exceeds max_bytes={max_bytes}",
                            encode_hex(&reading.node.0),
                            encode_hex(&reading.record.0),
                        ));
                    }
                }
            }
            Ok(_) => self.log(&format!(
                "Ignoring non-telemetry message on {NODE_TELEMETRY_KEY}"
            )),
            Err(error) => self.log(&format!(
                "Ignoring invalid telemetry on {NODE_TELEMETRY_KEY}: {error}"
            )),
        }
        Ok(())
    }

    /// Deletes the row acknowledged by `payload` when it is present.
    ///
    /// Returns `true` only when a spool row was deleted. A payload that does
    /// not decode as a matching version-2 `Ack` for `row`, or an acknowledgment
    /// for a row that is no longer in the spool, is ignored.
    async fn delete_if_acked(
        &mut self,
        row: &SpoolRow,
        payload: &[u8],
    ) -> Result<bool, SpoolError> {
        if !ack_matches(payload, &row.node_id, &row.record_id) {
            return Ok(false);
        }
        let deleted = self.spool.delete(&row.node_id, &row.record_id).await?;
        if deleted {
            let pending = self.spool.len().await?;
            self.log(&format!(
                "Acked node={} record={} pending={pending}",
                encode_hex(&row.node_id),
                encode_hex(&row.record_id),
            ));
        }
        Ok(deleted)
    }

    /// Takes the next pending row or same-node batch, queries the uplink, and
    /// settles it on a matching version-2 acknowledgment.
    ///
    /// With `batch_max == 1` this is exactly the single-row path. With
    /// `batch_max > 1` it selects up to `batch_max` lowest-`seq` rows for the
    /// node of the oldest pending row and sends their stored frames
    /// concatenated in one query.
    ///
    /// A missing, error, malformed, or non-matching reply leaves the selected
    /// rows pending and returns the backoff delay before the next attempt.
    async fn deliver_next(&mut self, uplink: &impl Uplink) -> Result<Delivery, SpoolError> {
        if self.batch_max > 1 {
            self.deliver_batch(uplink).await
        } else {
            self.deliver_single(uplink).await
        }
    }

    /// M1 single-row delivery: sends the lowest-`seq` pending frame unchanged.
    async fn deliver_single(&mut self, uplink: &impl Uplink) -> Result<Delivery, SpoolError> {
        let Some(row) = self.spool.next_pending().await? else {
            return Ok(Delivery::Idle);
        };
        let result = uplink.query(&row.payload, &[row.received_at_ms]).await;
        let mut acked = false;
        if let QueryResult::Replies(replies) = &result {
            for reply in replies {
                if let UplinkReply::Payload(payload) = reply
                    && self.delete_if_acked(&row, payload).await?
                {
                    acked = true;
                    break;
                }
            }
        }
        if acked {
            self.mark_acked();
            Ok(Delivery::Acked)
        } else {
            self.unacked(&row.node_id, &row.record_id).await
        }
    }

    /// Batched delivery: takes up to `batch_max` lowest-`seq` pending rows for
    /// the node of the oldest pending row, sends their stored frames
    /// concatenated in `seq` order as one query, and deletes every selected
    /// row listed in a matching version-2 ack.
    async fn deliver_batch(&mut self, uplink: &impl Uplink) -> Result<Delivery, SpoolError> {
        let rows = self.spool.next_pending_batch(self.batch_max).await?;
        let Some(oldest) = rows.first() else {
            return Ok(Delivery::Idle);
        };
        let node_id = oldest.node_id;
        let oldest_record_id = oldest.record_id;
        let mut query = Vec::new();
        for row in &rows {
            query.extend_from_slice(&row.payload);
        }
        self.log(&format!(
            "Batch query node={} records={}",
            encode_hex(&node_id),
            rows.len()
        ));
        let received_at_ms: Vec<_> = rows.iter().map(|row| row.received_at_ms).collect();
        let result = uplink.query(&query, &received_at_ms).await;
        let mut acked_records: Vec<RecordId> = Vec::new();
        if let QueryResult::Replies(replies) = &result {
            for reply in replies {
                if let UplinkReply::Payload(payload) = reply
                    && let Some(records) = matching_ack_records(payload, &node_id)
                {
                    for record in records.as_slice() {
                        if !acked_records.contains(record) {
                            acked_records.push(*record);
                        }
                    }
                }
            }
        }
        let mut deleted = 0usize;
        let mut pending = 0usize;
        for row in &rows {
            if acked_records.contains(&RecordId(row.record_id))
                && self.spool.delete(&row.node_id, &row.record_id).await?
            {
                deleted += 1;
                pending = self.spool.len().await?;
                self.log(&format!(
                    "Acked node={} record={} pending={pending}",
                    encode_hex(&row.node_id),
                    encode_hex(&row.record_id),
                ));
            }
        }
        if deleted > 0 {
            self.log(&format!(
                "Batch ack node={} records={deleted} pending={pending}",
                encode_hex(&node_id),
            ));
            self.mark_acked();
            Ok(Delivery::Acked)
        } else {
            self.unacked(&node_id, &oldest_record_id).await
        }
    }

    /// Resets retry state after a matching acknowledgment.
    fn mark_acked(&mut self) {
        self.backoff.reset();
        self.last_unavailable_log = None;
    }

    /// Records an unacknowledged attempt, logs a throttled `Uplink unavailable`
    /// line, advances the backoff, and returns the retry delay.
    async fn unacked(
        &mut self,
        node_id: &[u8; 16],
        record_id: &[u8; 16],
    ) -> Result<Delivery, SpoolError> {
        let pending = self.spool.len().await?;
        let retry_in = self.backoff.current();
        let now = Instant::now();
        let should_log = self
            .last_unavailable_log
            .is_none_or(|last| now.duration_since(last) >= UNAVAILABLE_LOG_INTERVAL);
        if should_log {
            self.log(&format!(
                "Uplink unavailable for node={} record={}; retrying in {} ms (pending={pending})",
                encode_hex(node_id),
                encode_hex(record_id),
                retry_in.as_millis(),
            ));
            self.last_unavailable_log = Some(now);
        }
        self.backoff.advance();
        Ok(Delivery::Unacked { retry_in })
    }
}

/// Returns the acknowledged record IDs when `payload` decodes as a version-2
/// `Ack` for `node_id`.
fn matching_ack_records(payload: &[u8], node_id: &[u8; 16]) -> Option<AckRecords> {
    match decode_v2(payload) {
        Ok(Message::Ack(ack)) if ack.node == NodeId(*node_id) => Some(ack.records),
        _ => None,
    }
}

/// Returns `true` when `payload` decodes as a version-2 `Ack` for `node_id`
/// whose `records` list contains `record_id`.
fn ack_matches(payload: &[u8], node_id: &[u8; 16], record_id: &[u8; 16]) -> bool {
    matching_ack_records(payload, node_id)
        .is_some_and(|records| records.as_slice().contains(&RecordId(*record_id)))
}

/// Zenoh-backed uplink that sends one stored telemetry frame or one
/// same-node batch of concatenated frames per query.
struct ZenohUplink<'a> {
    session: &'a zenoh::Session,
}

impl Uplink for ZenohUplink<'_> {
    async fn query(&self, payload: &[u8], received_at_ms: &[i64]) -> QueryResult {
        // Big-endian Unix milliseconds, one per frame. The frames themselves
        // stay as the node sent them.
        let received_at: Vec<u8> = received_at_ms
            .iter()
            .flat_map(|time| time.to_be_bytes())
            .collect();
        let replies = match self
            .session
            .get(TELEMETRY_KEY)
            .payload(payload.to_vec())
            .attachment(received_at)
            .timeout(QUERY_TIMEOUT)
            .await
        {
            Ok(replies) => replies,
            Err(_) => return QueryResult::Failed,
        };
        let mut collected = Vec::new();
        while let Ok(reply) = replies.recv_async().await {
            match reply.result() {
                Ok(sample) => {
                    collected.push(UplinkReply::Payload(sample.payload().to_bytes().to_vec()));
                }
                Err(_) => collected.push(UplinkReply::Error),
            }
        }
        QueryResult::Replies(collected)
    }
}

/// Sleeps until `deadline`, or forever when there is no pending retry.
async fn wait_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => {
            tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
        }
        None => std::future::pending::<()>().await,
    }
}

/// Uplink sink for `AppliedConfig` messages decoded from the field link.
trait AppliedConfigUplink {
    /// Publishes one encoded version-1 `AppliedConfig` frame on
    /// `bench/nodes/config-applied`.
    async fn publish_applied(&self, frame: &[u8]) -> Result<(), String>;
}

/// Zenoh-backed applied-config uplink.
struct ZenohAppliedConfig<'a> {
    session: &'a zenoh::Session,
}

impl AppliedConfigUplink for ZenohAppliedConfig<'_> {
    async fn publish_applied(&self, frame: &[u8]) -> Result<(), String> {
        self.session
            .put(APPLIED_CONFIG_KEY, frame.to_vec())
            .await
            .map_err(|error| error.to_string())
    }
}

/// Applies one decoded field-link message to the gateway state and uplink.
async fn handle_inbound(
    gateway: &mut Gateway,
    applied: &impl AppliedConfigUplink,
    inbound: Inbound,
) -> Result<(), SpoolError> {
    match inbound {
        Inbound::Telemetry {
            frame,
            received_at_ms,
        } => gateway.spool_frame_at(&frame, received_at_ms).await?,
        Inbound::AppliedConfig(config) => {
            let mut buffer = [0u8; 64];
            let message = Message::AppliedConfig(config);
            let frame =
                encode(&message, &mut buffer).expect("applied config fits in the frame buffer");
            match applied.publish_applied(frame).await {
                Ok(()) => gateway.log(&format!(
                    "Applied config from field link node={} revision={}",
                    encode_hex(&config.node.0),
                    config.revision.get(),
                )),
                Err(error) => gateway.log(&format!(
                    "Failed to publish applied config from field link: {error}"
                )),
            }
        }
    }
    Ok(())
}

/// Encodes one desired configuration for the field link and formats its log
/// line.
fn desired_config_output(desired: &ReportingConfig) -> Result<(Vec<u8>, String), String> {
    let line = field_link::encode_config_line(desired).map_err(|error| error.to_string())?;
    let message = format!(
        "Field link config node={} revision={} interval_ms={}",
        encode_hex(&desired.node.0),
        desired.revision.get(),
        desired.interval_ms.get(),
    );
    Ok((line, message))
}

/// Starts the field-link reader, writer, and `bench/nodes/config` bridge for
/// `paths`, returning the stream of decoded inbound messages.
async fn start_field_link(
    session: &zenoh::Session,
    paths: &FieldLinkPaths,
    log: &Logger,
) -> Result<mpsc::UnboundedReceiver<Inbound>, Box<dyn Error + Send + Sync>> {
    let configs = session.declare_subscriber(CONFIG_KEY).await?;
    let events = field_link::spawn_reader(paths.input.clone(), Arc::clone(log));
    let lines = field_link::spawn_writer(paths.output.clone(), Arc::clone(log));
    let bridge_log = Arc::clone(log);
    tokio::spawn(async move {
        loop {
            let sample = match configs.recv_async().await {
                Ok(sample) => sample,
                Err(error) => {
                    bridge_log(&format!("Field link config subscriber stopped: {error}"));
                    return;
                }
            };
            match decode(&sample.payload().to_bytes()) {
                Ok(Message::DesiredConfig(desired)) => match desired_config_output(&desired) {
                    Ok((line, message)) => {
                        bridge_log(&message);
                        if lines.send(line).is_err() {
                            bridge_log("Field link writer stopped");
                            return;
                        }
                    }
                    Err(error) => {
                        bridge_log(&format!("Ignoring invalid config on {CONFIG_KEY}: {error}"))
                    }
                },
                Ok(_) => bridge_log(&format!("Ignoring non-config message on {CONFIG_KEY}")),
                Err(error) => {
                    bridge_log(&format!("Ignoring invalid config on {CONFIG_KEY}: {error}"))
                }
            }
        }
    });
    Ok(events)
}

/// Waits for the next field-link event, or forever when no field link is
/// configured or its reader has stopped.
async fn next_field_event(events: &mut Option<mpsc::UnboundedReceiver<Inbound>>) -> Inbound {
    match events {
        Some(events) => loop {
            if let Some(event) = events.recv().await {
                return event;
            }
            std::future::pending::<()>().await;
        },
        None => std::future::pending().await,
    }
}

/// Runs the gateway loop: one task owns the spool and selects over node
/// samples, field-link events, and the retry/drain timer.
async fn run(
    session: zenoh::Session,
    mut gateway: Gateway,
    field_link: Option<FieldLinkPaths>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let nodes = session.declare_subscriber(NODE_TELEMETRY_KEY).await?;
    let pending = gateway.spool.len().await?;
    gateway.log(&format!(
        "Relaying node telemetry through durable spool {} (max_rows={}, pending={pending})",
        gateway.spool.path().display(),
        gateway.spool.max_rows(),
    ));
    let uplink = ZenohUplink { session: &session };
    let applied_uplink = ZenohAppliedConfig { session: &session };
    let mut field_events = match &field_link {
        Some(paths) => Some(start_field_link(&session, paths, &gateway.log).await?),
        None => None,
    };
    let mut retry_at: Option<Instant> = None;
    loop {
        while retry_at.is_none_or(|at| Instant::now() >= at) {
            match gateway.deliver_next(&uplink).await? {
                Delivery::Idle => {
                    retry_at = None;
                    break;
                }
                Delivery::Acked => retry_at = None,
                Delivery::Unacked { retry_in } => {
                    retry_at = Some(Instant::now() + retry_in);
                    break;
                }
            }
        }
        tokio::select! {
            sample = nodes.recv_async() => {
                let sample = sample?;
                gateway.spool_frame(&sample.payload().to_bytes()).await?;
            }
            event = next_field_event(&mut field_events) => {
                handle_inbound(&mut gateway, &applied_uplink, event).await?;
            }
            () = wait_until(retry_at) => {}
        }
    }
}

/// Compacts the spool at startup when the file is wasteful: more than
/// `4 * live_payload_bytes + COMPACT_SLACK_BYTES` bytes long. Logs
/// `Compacted spool <path> from <before> to <after> bytes` only when it runs.
async fn compact_spool_if_wasteful(spool: &mut Spool, log: &Logger) -> Result<(), SpoolError> {
    let path = spool.path().to_path_buf();
    let before = std::fs::metadata(&path).map_or(0, |meta| meta.len());
    let live = u64::try_from(spool.payload_bytes().await?).unwrap_or(u64::MAX);
    let threshold = live.saturating_mul(4).saturating_add(COMPACT_SLACK_BYTES);
    if before <= threshold {
        return Ok(());
    }
    spool.compact().await?;
    let after = std::fs::metadata(&path).map_or(0, |meta| meta.len());
    log(&format!(
        "Compacted spool {} from {before} to {after} bytes",
        path.display()
    ));
    Ok(())
}

#[tokio::main(worker_threads = 1)]
async fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    let config = parse_config(
        std::env::args().skip(1),
        std::env::var(SPOOL_PATH_ENV).ok(),
        std::env::var(SPOOL_MAX_ROWS_ENV).ok(),
        std::env::var(SPOOL_MAX_BYTES_ENV).ok(),
        std::env::var(FIELD_LINK_ENV).ok(),
        std::env::var(FIELD_LINK_OUT_ENV).ok(),
        std::env::var(SPOOL_BATCH_MAX_ENV).ok(),
    )?;
    let log: Logger = Arc::new(|line: &str| eprintln!("{line}"));
    let mut spool = Spool::open(
        &config.spool_path,
        config.spool_max_rows,
        config.spool_max_bytes,
    )
    .await?;
    compact_spool_if_wasteful(&mut spool, &log).await?;
    let session = zenoh::open(zenoh::Config::from_env()?).await?;
    run(
        session,
        Gateway::new(spool, log, config.spool_batch_max),
        config.field_link,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex as StdMutex;
    use wire_protocol::{Ack, AckRecords, Reading, ReportingConfig, encode};

    const NODE: NodeId = NodeId([1; 16]);

    fn sample(record_byte: u8, temperature_centi_c: i16) -> Reading {
        Reading {
            node: NODE,
            record: RecordId([record_byte; 16]),
            temperature_centi_c,
        }
    }

    fn telemetry_frame(reading: Reading) -> Vec<u8> {
        let mut buffer = [0u8; 64];
        encode(&Message::Telemetry(reading), &mut buffer)
            .expect("telemetry fits in 64 bytes")
            .to_vec()
    }

    fn ack_frame(node: NodeId, records: &[RecordId]) -> Vec<u8> {
        let mut buffer = [0u8; 512];
        encode(
            &Message::Ack(Ack {
                node,
                records: AckRecords::from_slice(records).expect("at most 16 records"),
            }),
            &mut buffer,
        )
        .expect("ack fits in 512 bytes")
        .to_vec()
    }

    fn spool_row(reading: Reading) -> SpoolRow {
        SpoolRow {
            node_id: reading.node.0,
            record_id: reading.record.0,
            payload: telemetry_frame(reading),
            received_at_ms: 0,
            committed_at_ms: 0,
        }
    }

    fn recording_logger() -> (Logger, Arc<StdMutex<Vec<String>>>) {
        let lines = Arc::new(StdMutex::new(Vec::new()));
        let sink = Arc::clone(&lines);
        let logger: Logger = Arc::new(move |line| {
            sink.lock()
                .expect("log mutex poisoned")
                .push(line.to_string());
        });
        (logger, lines)
    }

    fn hex(byte: u8) -> String {
        format!("{byte:02x}").repeat(16)
    }

    async fn gateway(
        dir: &tempfile::TempDir,
        max_rows: usize,
    ) -> (Gateway, Arc<StdMutex<Vec<String>>>) {
        gateway_with_batch(dir, max_rows, DEFAULT_SPOOL_MAX_BYTES, 1).await
    }

    async fn gateway_with_caps(
        dir: &tempfile::TempDir,
        max_rows: usize,
        max_bytes: usize,
    ) -> (Gateway, Arc<StdMutex<Vec<String>>>) {
        gateway_with_batch(dir, max_rows, max_bytes, 1).await
    }

    async fn gateway_with_batch(
        dir: &tempfile::TempDir,
        max_rows: usize,
        max_bytes: usize,
        batch_max: usize,
    ) -> (Gateway, Arc<StdMutex<Vec<String>>>) {
        let (log, lines) = recording_logger();
        let spool = Spool::open(dir.path().join("spool.db"), max_rows, max_bytes)
            .await
            .expect("spool opens");
        (Gateway::new(spool, log, batch_max), lines)
    }

    /// Fake uplink that replays canned query results and records payloads.
    struct FakeUplink {
        results: StdMutex<VecDeque<QueryResult>>,
        queries: StdMutex<Vec<Vec<u8>>>,
        received_at_ms: StdMutex<Vec<Vec<i64>>>,
    }

    impl FakeUplink {
        fn new(results: impl IntoIterator<Item = QueryResult>) -> Self {
            Self {
                results: StdMutex::new(results.into_iter().collect()),
                queries: StdMutex::new(Vec::new()),
                received_at_ms: StdMutex::new(Vec::new()),
            }
        }

        fn queries(&self) -> Vec<Vec<u8>> {
            self.queries.lock().unwrap().clone()
        }
    }

    impl Uplink for FakeUplink {
        async fn query(&self, payload: &[u8], received_at_ms: &[i64]) -> QueryResult {
            self.queries.lock().unwrap().push(payload.to_vec());
            self.received_at_ms
                .lock()
                .unwrap()
                .push(received_at_ms.to_vec());
            self.results
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(QueryResult::Failed)
        }
    }

    #[test]
    fn default_spool_configuration_uses_repository_local_path_and_10k_rows() {
        let config = parse_config(Vec::new(), None, None, None, None, None, None).unwrap();
        assert_eq!(config.spool_path, PathBuf::from("nixy-gateway-spool.db"));
        assert_eq!(config.spool_max_rows, 10_000);
        assert_eq!(config.spool_max_bytes, 16 * 1024 * 1024);
        assert_eq!(config.spool_max_bytes, DEFAULT_SPOOL_MAX_BYTES);
        assert_eq!(config.spool_batch_max, 1);
        assert_eq!(config.spool_batch_max, DEFAULT_SPOOL_BATCH_MAX);
        assert_eq!(config.field_link, None);
    }

    #[test]
    fn spool_path_comes_from_flag_or_environment_with_flag_precedence() {
        let from_env = parse_config(
            Vec::new(),
            Some("/tmp/env-spool.db".into()),
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(from_env.spool_path, PathBuf::from("/tmp/env-spool.db"));

        let from_flag = parse_config(
            [
                "--spool".to_string(),
                "/tmp/flag-spool.db".to_string(),
                "--spool-max-rows".to_string(),
                "5".to_string(),
            ],
            Some("/tmp/env-spool.db".into()),
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(from_flag.spool_path, PathBuf::from("/tmp/flag-spool.db"));
        assert_eq!(from_flag.spool_max_rows, 5);

        let inline = parse_config(
            ["--spool=/tmp/inline.db".to_string()],
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(inline.spool_path, PathBuf::from("/tmp/inline.db"));

        let empty_env = parse_config(
            Vec::new(),
            Some(String::new()),
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(empty_env.spool_path, PathBuf::from(DEFAULT_SPOOL_PATH));

        assert!(parse_config(["--spool".to_string()], None, None, None, None, None, None).is_err());
        assert!(
            parse_config(["--spool=".to_string()], None, None, None, None, None, None).is_err()
        );
        assert!(
            parse_config(
                ["--spool".to_string(), String::new()],
                None,
                None,
                None,
                None,
                None,
                None
            )
            .is_err()
        );
    }

    #[test]
    fn spool_max_rows_comes_from_flag_or_environment_with_flag_precedence() {
        let from_env =
            parse_config(Vec::new(), None, Some("42".into()), None, None, None, None).unwrap();
        assert_eq!(from_env.spool_max_rows, 42);

        let from_flag = parse_config(
            ["--spool-max-rows".to_string(), "7".to_string()],
            None,
            Some("42".into()),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(from_flag.spool_max_rows, 7);

        let inline = parse_config(
            ["--spool-max-rows=9".to_string()],
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(inline.spool_max_rows, 9);

        let empty_env = parse_config(
            Vec::new(),
            None,
            Some(String::new()),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(empty_env.spool_max_rows, DEFAULT_SPOOL_MAX_ROWS);

        for args in [
            vec!["--spool-max-rows".to_string()],
            vec!["--spool-max-rows".to_string(), "0".to_string()],
            vec!["--spool-max-rows=0".to_string()],
            vec!["--spool-max-rows".to_string(), "abc".to_string()],
            vec!["--spool-max-rows=".to_string()],
        ] {
            assert!(
                parse_config(args.clone(), None, None, None, None, None, None).is_err(),
                "{args:?}"
            );
        }
        assert!(parse_config(Vec::new(), None, Some("0".into()), None, None, None, None).is_err());
        assert!(
            parse_config(Vec::new(), None, Some("abc".into()), None, None, None, None).is_err()
        );
    }

    #[test]
    fn spool_max_bytes_comes_from_flag_or_environment_with_flag_precedence() {
        let from_env = parse_config(
            Vec::new(),
            None,
            None,
            Some("4096".into()),
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(from_env.spool_max_bytes, 4096);

        let from_flag = parse_config(
            ["--spool-max-bytes".to_string(), "2048".to_string()],
            None,
            None,
            Some("4096".into()),
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(from_flag.spool_max_bytes, 2048);

        let inline = parse_config(
            ["--spool-max-bytes=512".to_string()],
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(inline.spool_max_bytes, 512);

        let empty_env = parse_config(
            Vec::new(),
            None,
            None,
            Some(String::new()),
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(empty_env.spool_max_bytes, DEFAULT_SPOOL_MAX_BYTES);

        for args in [
            vec!["--spool-max-bytes".to_string()],
            vec!["--spool-max-bytes".to_string(), "0".to_string()],
            vec!["--spool-max-bytes=0".to_string()],
            vec!["--spool-max-bytes".to_string(), "abc".to_string()],
            vec!["--spool-max-bytes=".to_string()],
        ] {
            assert!(
                parse_config(args.clone(), None, None, None, None, None, None).is_err(),
                "{args:?}"
            );
        }
        assert!(parse_config(Vec::new(), None, None, Some("0".into()), None, None, None).is_err());
        assert!(
            parse_config(Vec::new(), None, None, Some("abc".into()), None, None, None).is_err()
        );
    }

    #[test]
    fn spool_batch_max_comes_from_flag_or_environment_with_flag_precedence() {
        let default = parse_config(Vec::new(), None, None, None, None, None, None).unwrap();
        assert_eq!(default.spool_batch_max, DEFAULT_SPOOL_BATCH_MAX);
        assert_eq!(default.spool_batch_max, 1);

        let from_env =
            parse_config(Vec::new(), None, None, None, None, None, Some("16".into())).unwrap();
        assert_eq!(from_env.spool_batch_max, 16);

        let from_flag = parse_config(
            ["--spool-batch-max".to_string(), "1".to_string()],
            None,
            None,
            None,
            None,
            None,
            Some("16".into()),
        )
        .unwrap();
        assert_eq!(from_flag.spool_batch_max, 1);

        let inline = parse_config(
            ["--spool-batch-max=16".to_string()],
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(inline.spool_batch_max, 16);

        let empty_env = parse_config(
            Vec::new(),
            None,
            None,
            None,
            None,
            None,
            Some(String::new()),
        )
        .unwrap();
        assert_eq!(empty_env.spool_batch_max, DEFAULT_SPOOL_BATCH_MAX);

        for args in [
            vec!["--spool-batch-max".to_string()],
            vec!["--spool-batch-max".to_string(), "0".to_string()],
            vec!["--spool-batch-max=0".to_string()],
            vec!["--spool-batch-max".to_string(), "17".to_string()],
            vec!["--spool-batch-max=17".to_string()],
            vec!["--spool-batch-max".to_string(), "abc".to_string()],
            vec!["--spool-batch-max=abc".to_string()],
            vec!["--spool-batch-max".to_string(), "1.5".to_string()],
            vec!["--spool-batch-max".to_string(), "-1".to_string()],
            vec!["--spool-batch-max=".to_string()],
        ] {
            assert!(
                parse_config(args.clone(), None, None, None, None, None, None).is_err(),
                "{args:?}"
            );
        }
        for env in ["0", "17", "abc", "1.5", "-1"] {
            assert!(
                parse_config(
                    Vec::new(),
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some(env.to_string())
                )
                .is_err(),
                "{env}"
            );
        }

        let error = parse_config(
            ["--spool-batch-max=17".to_string()],
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap_err();
        assert!(error.contains("--spool-batch-max"), "error was: {error}");
    }

    #[test]
    fn unknown_flags_and_positional_arguments_are_rejected() {
        let error =
            parse_config(["--bogus".to_string()], None, None, None, None, None, None).unwrap_err();
        assert!(
            error.contains("unknown edge-gateway option: --bogus"),
            "error was: {error}"
        );

        let error = parse_config(
            ["positional".to_string()],
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap_err();
        assert!(
            error.contains("unexpected edge-gateway argument: positional"),
            "error was: {error}"
        );
    }

    #[test]
    fn field_link_paths_come_from_flags_or_environment_with_flag_precedence() {
        let from_env = parse_config(
            Vec::new(),
            None,
            None,
            None,
            Some("/tmp/env-in".into()),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            from_env.field_link,
            Some(FieldLinkPaths {
                input: PathBuf::from("/tmp/env-in"),
                output: PathBuf::from("/tmp/env-in"),
            })
        );

        let both_env = parse_config(
            Vec::new(),
            None,
            None,
            None,
            Some("/tmp/env-in".into()),
            Some("/tmp/env-out".into()),
            None,
        )
        .unwrap();
        assert_eq!(
            both_env.field_link,
            Some(FieldLinkPaths {
                input: PathBuf::from("/tmp/env-in"),
                output: PathBuf::from("/tmp/env-out"),
            })
        );

        let flags = parse_config(
            [
                "--field-link".to_string(),
                "/tmp/flag-in".to_string(),
                "--field-link-out".to_string(),
                "/tmp/flag-out".to_string(),
            ],
            None,
            None,
            None,
            Some("/tmp/env-in".into()),
            Some("/tmp/env-out".into()),
            None,
        )
        .unwrap();
        assert_eq!(
            flags.field_link,
            Some(FieldLinkPaths {
                input: PathBuf::from("/tmp/flag-in"),
                output: PathBuf::from("/tmp/flag-out"),
            })
        );

        let inline = parse_config(
            [
                "--field-link=/tmp/inline-in".to_string(),
                "--field-link-out=/tmp/inline-out".to_string(),
            ],
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            inline.field_link,
            Some(FieldLinkPaths {
                input: PathBuf::from("/tmp/inline-in"),
                output: PathBuf::from("/tmp/inline-out"),
            })
        );

        // Each setting takes the flag over the environment independently.
        let mixed = parse_config(
            ["--field-link".to_string(), "/tmp/flag-in".to_string()],
            None,
            None,
            None,
            Some("/tmp/env-in".into()),
            Some("/tmp/env-out".into()),
            None,
        )
        .unwrap();
        assert_eq!(
            mixed.field_link,
            Some(FieldLinkPaths {
                input: PathBuf::from("/tmp/flag-in"),
                output: PathBuf::from("/tmp/env-out"),
            })
        );

        let empty_env = parse_config(
            Vec::new(),
            None,
            None,
            None,
            Some(String::new()),
            Some(String::new()),
            None,
        )
        .unwrap();
        assert_eq!(empty_env.field_link, None);
    }

    #[test]
    fn field_link_validation_rejects_empty_missing_and_output_only_values() {
        for args in [
            vec!["--field-link".to_string()],
            vec!["--field-link=".to_string()],
            vec!["--field-link".to_string(), String::new()],
            vec!["--field-link-out".to_string()],
            vec!["--field-link-out=".to_string()],
            vec!["--field-link-out".to_string(), String::new()],
        ] {
            assert!(
                parse_config(args.clone(), None, None, None, None, None, None).is_err(),
                "{args:?}"
            );
        }

        let error = parse_config(
            ["--field-link-out".to_string(), "/tmp/out".to_string()],
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap_err();
        assert!(
            error.contains("--field-link-out requires --field-link"),
            "error was: {error}"
        );

        let error = parse_config(
            Vec::new(),
            None,
            None,
            None,
            None,
            Some("/tmp/out".into()),
            None,
        )
        .unwrap_err();
        assert!(
            error.contains("--field-link-out requires --field-link"),
            "error was: {error}"
        );

        assert!(
            parse_config(
                Vec::new(),
                None,
                None,
                None,
                Some(String::new()),
                Some("/tmp/out".into()),
                None
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn spool_frame_commits_valid_telemetry_and_logs_after_commit() {
        let dir = tempfile::tempdir().unwrap();
        let (mut gateway, lines) = gateway(&dir, 10).await;
        let reading = sample(2, 2001);
        let frame = telemetry_frame(reading);

        gateway.spool_frame(&frame).await.unwrap();
        assert_eq!(gateway.spool.len().await.unwrap(), 1);
        let row = gateway.spool.next_pending().await.unwrap().unwrap();
        assert_eq!(row.node_id, NODE.0);
        assert_eq!(row.record_id, reading.record.0);
        assert_eq!(row.payload, frame);
        assert!(row.received_at_ms > 0);
        assert!(row.committed_at_ms >= row.received_at_ms);
        assert_eq!(
            *lines.lock().unwrap(),
            vec![format!("Spooled node={} record={}", hex(1), hex(2))]
        );

        // A duplicate frame keeps the original row and is logged as ignored.
        let original_received = row.received_at_ms;
        gateway.spool_frame(&frame).await.unwrap();
        assert_eq!(gateway.spool.len().await.unwrap(), 1);
        let row = gateway.spool.next_pending().await.unwrap().unwrap();
        assert_eq!(row.received_at_ms, original_received);
        assert_eq!(
            lines.lock().unwrap().last().unwrap(),
            &format!("Duplicate node={} record={} ignored", hex(1), hex(2))
        );
    }

    #[tokio::test]
    async fn spool_frame_logs_and_drops_invalid_and_non_telemetry_frames() {
        let dir = tempfile::tempdir().unwrap();
        let (mut gateway, lines) = gateway(&dir, 10).await;

        gateway.spool_frame(b"not a frame").await.unwrap();
        let mut buffer = [0u8; 64];
        let config = ReportingConfig {
            node: NODE,
            revision: std::num::NonZeroU32::new(1).unwrap(),
            interval_ms: std::num::NonZeroU32::new(250).unwrap(),
        };
        let desired = encode(&Message::DesiredConfig(config), &mut buffer)
            .unwrap()
            .to_vec();
        gateway.spool_frame(&desired).await.unwrap();

        assert_eq!(gateway.spool.len().await.unwrap(), 0);
        let lines = lines.lock().unwrap();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("Ignoring invalid telemetry"));
        assert_eq!(
            lines[1],
            "Ignoring non-telemetry message on bench/nodes/telemetry"
        );
    }

    fn hex_bytes(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    fn hex_decode(value: &str) -> Vec<u8> {
        value
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| {
                let high = char::from(pair[0]).to_digit(16).unwrap() as u8;
                let low = char::from(pair[1]).to_digit(16).unwrap() as u8;
                (high << 4) | low
            })
            .collect()
    }

    #[derive(Default)]
    struct RecordingAppliedConfig {
        published: StdMutex<Vec<Vec<u8>>>,
        fail: bool,
    }

    impl RecordingAppliedConfig {
        fn published(&self) -> Vec<Vec<u8>> {
            self.published.lock().unwrap().clone()
        }
    }

    impl AppliedConfigUplink for RecordingAppliedConfig {
        async fn publish_applied(&self, frame: &[u8]) -> Result<(), String> {
            if self.fail {
                return Err("publish failed".to_string());
            }
            self.published.lock().unwrap().push(frame.to_vec());
            Ok(())
        }
    }

    #[tokio::test]
    async fn field_link_telemetry_line_is_spooled_through_the_gateway() {
        let dir = tempfile::tempdir().unwrap();
        let (mut gateway, lines) = gateway(&dir, 10).await;
        let applied = RecordingAppliedConfig::default();
        let line = b"TELEMETRY 010002020202020202020202020202020202000000000000000000000000000000019c31\r\n";
        let received_at_ms = 1_700_000_000_123;
        let field_link::LineOutcome::Inbound(inbound) =
            field_link::decode_input_line(line, received_at_ms)
        else {
            panic!("golden telemetry line should decode");
        };

        handle_inbound(&mut gateway, &applied, inbound)
            .await
            .unwrap();

        assert_eq!(gateway.spool.len().await.unwrap(), 1);
        let row = gateway.spool.next_pending().await.unwrap().unwrap();
        assert_eq!(row.node_id, [2; 16]);
        assert_eq!(row.record_id, 1_u128.to_be_bytes());
        assert_eq!(row.received_at_ms, received_at_ms);
        assert_eq!(
            row.payload,
            hex_decode("010002020202020202020202020202020202000000000000000000000000000000019c31")
        );
        assert_eq!(
            *lines.lock().unwrap(),
            vec![format!(
                "Spooled node={} record={}",
                hex(2),
                hex_bytes(&1_u128.to_be_bytes())
            )]
        );
        assert!(applied.published().is_empty());

        // A repeated line keeps the original row and logs a duplicate.
        let field_link::LineOutcome::Inbound(duplicate) =
            field_link::decode_input_line(line, received_at_ms + 50)
        else {
            panic!("golden telemetry line should decode");
        };
        handle_inbound(&mut gateway, &applied, duplicate)
            .await
            .unwrap();
        assert_eq!(gateway.spool.len().await.unwrap(), 1);
        assert_eq!(
            lines.lock().unwrap().last().unwrap(),
            &format!(
                "Duplicate node={} record={} ignored",
                hex(2),
                hex_bytes(&1_u128.to_be_bytes())
            )
        );
    }

    #[tokio::test]
    async fn field_link_applied_line_is_published_and_logged() {
        let dir = tempfile::tempdir().unwrap();
        let (mut gateway, lines) = gateway(&dir, 10).await;
        let applied = RecordingAppliedConfig::default();
        let line = b"APPLIED 010202020202020202020202020202020202010a\r\n";
        let field_link::LineOutcome::Inbound(inbound) = field_link::decode_input_line(line, 1)
        else {
            panic!("golden applied line should decode");
        };

        handle_inbound(&mut gateway, &applied, inbound)
            .await
            .unwrap();

        assert_eq!(
            applied.published(),
            vec![hex_decode("010202020202020202020202020202020202010a")]
        );
        assert_eq!(
            *lines.lock().unwrap(),
            vec![format!(
                "Applied config from field link node={} revision=1",
                hex(2)
            )]
        );
        assert_eq!(gateway.spool.len().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn field_link_applied_publish_failure_is_logged() {
        let dir = tempfile::tempdir().unwrap();
        let (mut gateway, lines) = gateway(&dir, 10).await;
        let applied = RecordingAppliedConfig {
            fail: true,
            ..RecordingAppliedConfig::default()
        };
        let line = b"APPLIED 010202020202020202020202020202020202010a\r\n";
        let field_link::LineOutcome::Inbound(inbound) = field_link::decode_input_line(line, 1)
        else {
            panic!("golden applied line should decode");
        };

        handle_inbound(&mut gateway, &applied, inbound)
            .await
            .unwrap();

        assert_eq!(
            *lines.lock().unwrap(),
            vec!["Failed to publish applied config from field link: publish failed".to_string()]
        );
    }

    #[test]
    fn desired_config_output_encodes_the_config_line_and_log() {
        let desired = ReportingConfig {
            node: NodeId([2; 16]),
            revision: std::num::NonZeroU32::new(1).unwrap(),
            interval_ms: std::num::NonZeroU32::new(10).unwrap(),
        };
        let (line, message) = desired_config_output(&desired).unwrap();
        assert_eq!(line, b"CONFIG 010102020202020202020202020202020202010a\r\n");
        assert_eq!(
            message,
            format!(
                "Field link config node={} revision=1 interval_ms=10",
                hex(2)
            )
        );
    }

    #[tokio::test]
    async fn spool_frame_logs_each_evicted_row() {
        let dir = tempfile::tempdir().unwrap();
        let (mut gateway, lines) = gateway(&dir, 1).await;

        gateway
            .spool_frame(&telemetry_frame(sample(1, 2000)))
            .await
            .unwrap();
        gateway
            .spool_frame(&telemetry_frame(sample(2, 2000)))
            .await
            .unwrap();

        assert_eq!(gateway.spool.len().await.unwrap(), 1);
        assert_eq!(
            gateway
                .spool
                .next_pending()
                .await
                .unwrap()
                .unwrap()
                .record_id,
            sample(2, 2000).record.0
        );
        let lines = lines.lock().unwrap();
        assert_eq!(
            *lines,
            vec![
                format!("Spooled node={} record={}", hex(1), hex(1)),
                format!("Spooled node={} record={}", hex(1), hex(2)),
                format!(
                    "Evicted oldest node={} record={} (spool max_rows=1)",
                    hex(1),
                    hex(1)
                ),
            ]
        );
    }

    #[tokio::test]
    async fn ack_deletes_the_pending_row_and_resets_backoff() {
        let dir = tempfile::tempdir().unwrap();
        let (mut gateway, lines) = gateway(&dir, 10).await;
        let reading = sample(2, 2001);
        let frame = telemetry_frame(reading);
        gateway.spool_frame(&frame).await.unwrap();

        // One failed attempt first so the backoff is advanced.
        let failing = FakeUplink::new([QueryResult::Failed]);
        assert_eq!(
            gateway.deliver_next(&failing).await.unwrap(),
            Delivery::Unacked {
                retry_in: INITIAL_BACKOFF
            }
        );
        assert_eq!(gateway.spool.len().await.unwrap(), 1);

        let ack = ack_frame(reading.node, &[reading.record]);
        let uplink = FakeUplink::new([QueryResult::Replies(vec![UplinkReply::Payload(ack)])]);
        assert_eq!(
            gateway.deliver_next(&uplink).await.unwrap(),
            Delivery::Acked
        );
        assert_eq!(gateway.spool.len().await.unwrap(), 0);
        assert_eq!(gateway.spool.next_pending().await.unwrap(), None);
        // The stored frame was sent unchanged.
        assert_eq!(uplink.queries(), vec![frame]);
        assert_eq!(
            lines.lock().unwrap().last().unwrap(),
            &format!("Acked node={} record={} pending=0", hex(1), hex(2))
        );
        // The successful ack resets the backoff to 500 ms.
        assert_eq!(gateway.backoff.current(), INITIAL_BACKOFF);

        // A later failure starts again from the initial backoff.
        gateway
            .spool_frame(&telemetry_frame(sample(3, 2001)))
            .await
            .unwrap();
        let failing = FakeUplink::new([QueryResult::Failed]);
        assert_eq!(
            gateway.deliver_next(&failing).await.unwrap(),
            Delivery::Unacked {
                retry_in: INITIAL_BACKOFF
            }
        );
    }

    #[tokio::test]
    async fn ack_accepts_any_matching_record_in_a_multi_record_ack() {
        let dir = tempfile::tempdir().unwrap();
        let (mut gateway, _lines) = gateway(&dir, 10).await;
        let reading = sample(2, 2001);
        gateway
            .spool_frame(&telemetry_frame(reading))
            .await
            .unwrap();

        let ack = ack_frame(
            reading.node,
            &[RecordId([9; 16]), reading.record, RecordId([8; 16])],
        );
        let uplink = FakeUplink::new([QueryResult::Replies(vec![UplinkReply::Payload(ack)])]);
        assert_eq!(
            gateway.deliver_next(&uplink).await.unwrap(),
            Delivery::Acked
        );
        assert_eq!(gateway.spool.len().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn wrong_node_ack_keeps_the_row_pending() {
        let dir = tempfile::tempdir().unwrap();
        let (mut gateway, lines) = gateway(&dir, 10).await;
        let reading = sample(2, 2001);
        gateway
            .spool_frame(&telemetry_frame(reading))
            .await
            .unwrap();

        let ack = ack_frame(NodeId([9; 16]), &[reading.record]);
        let uplink = FakeUplink::new([QueryResult::Replies(vec![UplinkReply::Payload(ack)])]);
        assert_eq!(
            gateway.deliver_next(&uplink).await.unwrap(),
            Delivery::Unacked {
                retry_in: INITIAL_BACKOFF
            }
        );
        assert_eq!(gateway.spool.len().await.unwrap(), 1);
        assert_eq!(
            gateway
                .spool
                .next_pending()
                .await
                .unwrap()
                .unwrap()
                .record_id,
            reading.record.0
        );
        assert!(
            lines
                .lock()
                .unwrap()
                .iter()
                .any(|line| line.starts_with("Uplink unavailable"))
        );
    }

    #[tokio::test]
    async fn ack_without_the_row_record_keeps_the_row_pending() {
        let dir = tempfile::tempdir().unwrap();
        let (mut gateway, _lines) = gateway(&dir, 10).await;
        let reading = sample(2, 2001);
        gateway
            .spool_frame(&telemetry_frame(reading))
            .await
            .unwrap();

        // Same node, but the ack lists a different record.
        let ack = ack_frame(reading.node, &[RecordId([3; 16])]);
        let uplink = FakeUplink::new([QueryResult::Replies(vec![UplinkReply::Payload(ack)])]);
        assert_eq!(
            gateway.deliver_next(&uplink).await.unwrap(),
            Delivery::Unacked {
                retry_in: INITIAL_BACKOFF
            }
        );
        assert_eq!(gateway.spool.len().await.unwrap(), 1);

        // A v1 telemetry frame and garbage are not acknowledgments either.
        for payload in [telemetry_frame(sample(2, 2001)), b"not an ack".to_vec()] {
            let uplink =
                FakeUplink::new([QueryResult::Replies(vec![UplinkReply::Payload(payload)])]);
            assert!(matches!(
                gateway.deliver_next(&uplink).await.unwrap(),
                Delivery::Unacked { .. }
            ));
            assert_eq!(gateway.spool.len().await.unwrap(), 1);
        }
    }

    fn reading(node_byte: u8, record_byte: u8) -> Reading {
        Reading {
            node: NodeId([node_byte; 16]),
            record: RecordId([record_byte; 16]),
            temperature_centi_c: 2_000 + i16::from(record_byte),
        }
    }

    #[tokio::test]
    async fn batch_query_selects_same_node_rows_in_seq_order_and_deletes_acked_rows() {
        let dir = tempfile::tempdir().unwrap();
        let (mut gateway, lines) = gateway_with_batch(&dir, 10, DEFAULT_SPOOL_MAX_BYTES, 2).await;
        let a1 = reading(1, 2);
        let b1 = reading(9, 3);
        let a2 = reading(1, 4);
        let a3 = reading(1, 5);
        for reading in [a1, b1, a2, a3] {
            gateway
                .spool_frame(&telemetry_frame(reading))
                .await
                .unwrap();
        }
        lines.lock().unwrap().clear();
        let sent = gateway.spool.next_pending_batch(2).await.unwrap();

        let ack = ack_frame(a1.node, &[a1.record, a2.record]);
        let uplink = FakeUplink::new([QueryResult::Replies(vec![UplinkReply::Payload(ack)])]);
        assert_eq!(
            gateway.deliver_next(&uplink).await.unwrap(),
            Delivery::Acked
        );

        // Only the two lowest-seq rows for node A were sent, concatenated in
        // seq order; node B's row and node A's third row were not sent.
        assert_eq!(
            uplink.queries(),
            vec![[telemetry_frame(a1), telemetry_frame(a2)].concat()]
        );
        assert_eq!(
            *uplink.received_at_ms.lock().unwrap(),
            [sent
                .iter()
                .map(|row| row.received_at_ms)
                .collect::<Vec<_>>()]
        );
        let mut remaining = Vec::new();
        while let Some(row) = gateway.spool.next_pending().await.unwrap() {
            remaining.push(row.record_id);
            assert!(
                gateway
                    .spool
                    .delete(&row.node_id, &row.record_id)
                    .await
                    .unwrap()
            );
        }
        assert_eq!(remaining, vec![b1.record.0, a3.record.0]);
        assert_eq!(
            *lines.lock().unwrap(),
            vec![
                format!("Batch query node={} records=2", hex(1)),
                format!("Acked node={} record={} pending=3", hex(1), hex(2)),
                format!("Acked node={} record={} pending=2", hex(1), hex(4)),
                format!("Batch ack node={} records=2 pending=2", hex(1)),
            ]
        );
    }

    #[tokio::test]
    async fn batch_partial_ack_deletes_only_listed_rows_and_keeps_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let (mut gateway, lines) = gateway_with_batch(&dir, 10, DEFAULT_SPOOL_MAX_BYTES, 16).await;
        let a1 = reading(1, 2);
        let a2 = reading(1, 3);
        let a3 = reading(1, 4);
        for reading in [a1, a2, a3] {
            gateway
                .spool_frame(&telemetry_frame(reading))
                .await
                .unwrap();
        }
        lines.lock().unwrap().clear();

        // The ack lists the first and third selected records only.
        let ack = ack_frame(a1.node, &[a1.record, a3.record]);
        let uplink = FakeUplink::new([QueryResult::Replies(vec![UplinkReply::Payload(ack)])]);
        assert_eq!(
            gateway.deliver_next(&uplink).await.unwrap(),
            Delivery::Acked
        );
        assert_eq!(
            uplink.queries(),
            vec![
                [
                    telemetry_frame(a1),
                    telemetry_frame(a2),
                    telemetry_frame(a3)
                ]
                .concat()
            ]
        );
        assert_eq!(gateway.spool.len().await.unwrap(), 1);
        assert_eq!(
            gateway
                .spool
                .next_pending()
                .await
                .unwrap()
                .unwrap()
                .record_id,
            a2.record.0
        );
        assert_eq!(
            *lines.lock().unwrap(),
            vec![
                format!("Batch query node={} records=3", hex(1)),
                format!("Acked node={} record={} pending=2", hex(1), hex(2)),
                format!("Acked node={} record={} pending=1", hex(1), hex(4)),
                format!("Batch ack node={} records=2 pending=1", hex(1)),
            ]
        );

        // The remaining row is sent alone in the next batch query and acked.
        lines.lock().unwrap().clear();
        let ack = ack_frame(a2.node, &[a2.record]);
        let uplink = FakeUplink::new([QueryResult::Replies(vec![UplinkReply::Payload(ack)])]);
        assert_eq!(
            gateway.deliver_next(&uplink).await.unwrap(),
            Delivery::Acked
        );
        assert_eq!(uplink.queries(), vec![telemetry_frame(a2)]);
        assert_eq!(gateway.spool.len().await.unwrap(), 0);
        assert_eq!(
            *lines.lock().unwrap(),
            vec![
                format!("Batch query node={} records=1", hex(1)),
                format!("Acked node={} record={} pending=0", hex(1), hex(3)),
                format!("Batch ack node={} records=1 pending=0", hex(1)),
            ]
        );
    }

    #[tokio::test]
    async fn batch_wrong_node_and_missing_ack_keep_all_rows_pending() {
        let dir = tempfile::tempdir().unwrap();
        let (mut gateway, lines) = gateway_with_batch(&dir, 10, DEFAULT_SPOOL_MAX_BYTES, 4).await;
        let a1 = reading(1, 2);
        let a2 = reading(1, 3);
        for reading in [a1, a2] {
            gateway
                .spool_frame(&telemetry_frame(reading))
                .await
                .unwrap();
        }
        lines.lock().unwrap().clear();
        let payload = [telemetry_frame(a1), telemetry_frame(a2)].concat();

        let wrong_node = ack_frame(NodeId([9; 16]), &[a1.record, a2.record]);
        let wrong_record = ack_frame(a1.node, &[RecordId([8; 16])]);
        let uplink = FakeUplink::new([
            QueryResult::Replies(vec![UplinkReply::Payload(wrong_node)]),
            QueryResult::Replies(vec![UplinkReply::Payload(wrong_record)]),
            QueryResult::Replies(vec![]),
            QueryResult::Replies(vec![UplinkReply::Error]),
            QueryResult::Failed,
        ]);
        for _ in 0..5 {
            assert!(
                matches!(
                    gateway.deliver_next(&uplink).await.unwrap(),
                    Delivery::Unacked { .. }
                ),
                "rows must stay pending"
            );
            assert_eq!(gateway.spool.len().await.unwrap(), 2);
        }
        assert_eq!(uplink.queries(), vec![payload; 5]);
        let lines = lines.lock().unwrap();
        let batch_queries = lines
            .iter()
            .filter(|line| line.starts_with("Batch query node="))
            .count();
        assert_eq!(batch_queries, 5);
        assert!(lines.iter().all(|line| !line.starts_with("Batch ack")));
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("Uplink unavailable"))
        );
    }

    #[tokio::test]
    async fn batch_one_behaviour_matches_single_frame_m1_path() {
        let dir = tempfile::tempdir().unwrap();
        let (mut gateway, lines) = gateway(&dir, 10).await;
        assert_eq!(gateway.batch_max, 1);
        let a1 = reading(1, 2);
        let a2 = reading(1, 3);
        gateway.spool_frame(&telemetry_frame(a1)).await.unwrap();
        gateway.spool_frame(&telemetry_frame(a2)).await.unwrap();
        lines.lock().unwrap().clear();

        // Acking the first row sends only its frame, not a concatenated batch.
        let ack = ack_frame(a1.node, &[a1.record]);
        let uplink = FakeUplink::new([QueryResult::Replies(vec![UplinkReply::Payload(ack)])]);
        assert_eq!(
            gateway.deliver_next(&uplink).await.unwrap(),
            Delivery::Acked
        );
        assert_eq!(uplink.queries(), vec![telemetry_frame(a1)]);
        assert_eq!(gateway.spool.len().await.unwrap(), 1);
        assert_eq!(
            *lines.lock().unwrap(),
            vec![format!("Acked node={} record={} pending=1", hex(1), hex(2))]
        );
    }

    #[tokio::test]
    async fn timeout_error_and_reply_err_keep_the_row_and_back_off_to_5s() {
        let dir = tempfile::tempdir().unwrap();
        let (mut gateway, lines) = gateway(&dir, 10).await;
        let reading = sample(2, 2001);
        let frame = telemetry_frame(reading);
        gateway.spool_frame(&frame).await.unwrap();
        lines.lock().unwrap().clear();

        let uplink = FakeUplink::new([
            QueryResult::Replies(vec![]),
            QueryResult::Failed,
            QueryResult::Replies(vec![UplinkReply::Error]),
            QueryResult::Replies(vec![]),
            QueryResult::Failed,
            QueryResult::Replies(vec![UplinkReply::Error]),
            QueryResult::Replies(vec![UplinkReply::Payload(ack_frame(
                reading.node,
                &[reading.record],
            ))]),
        ]);
        let mut delays = Vec::new();
        for _ in 0..6 {
            let Delivery::Unacked { retry_in } = gateway.deliver_next(&uplink).await.unwrap()
            else {
                panic!("expected the row to stay pending");
            };
            delays.push(retry_in);
            assert_eq!(gateway.spool.len().await.unwrap(), 1);
        }
        assert_eq!(
            delays,
            vec![
                Duration::from_millis(500),
                Duration::from_millis(1_000),
                Duration::from_millis(2_000),
                Duration::from_millis(4_000),
                Duration::from_millis(5_000),
                Duration::from_millis(5_000),
            ]
        );
        // Every retry sent the same stored frame, oldest-first.
        assert_eq!(uplink.queries(), vec![frame.clone(); 6]);

        // The final attempt acknowledges and deletes the row.
        assert_eq!(
            gateway.deliver_next(&uplink).await.unwrap(),
            Delivery::Acked
        );
        assert_eq!(gateway.spool.len().await.unwrap(), 0);
        assert_eq!(uplink.queries(), vec![frame; 7]);

        // The failure log is throttled to at most once per second.
        let lines = lines.lock().unwrap();
        let unavailable: Vec<&String> = lines
            .iter()
            .filter(|line| line.starts_with("Uplink unavailable"))
            .collect();
        assert_eq!(unavailable.len(), 1, "lines were: {lines:?}");
        assert_eq!(
            unavailable[0],
            &format!(
                "Uplink unavailable for node={} record={}; retrying in 500 ms (pending=1)",
                hex(1),
                hex(2)
            )
        );
    }

    #[tokio::test]
    async fn ack_for_unknown_row_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let (mut gateway, lines) = gateway(&dir, 10).await;
        let known = sample(2, 2001);
        gateway.spool_frame(&telemetry_frame(known)).await.unwrap();
        lines.lock().unwrap().clear();

        // A matching ack for a row that is not in the spool deletes nothing.
        let unknown = sample(9, 2001);
        let unknown_ack = ack_frame(unknown.node, &[unknown.record]);
        assert!(
            !gateway
                .delete_if_acked(&spool_row(unknown), &unknown_ack)
                .await
                .unwrap()
        );
        assert_eq!(gateway.spool.len().await.unwrap(), 1);
        assert_eq!(
            gateway
                .spool
                .next_pending()
                .await
                .unwrap()
                .unwrap()
                .record_id,
            known.record.0
        );
        assert!(lines.lock().unwrap().is_empty());

        // A reply acking an unknown record does not settle the in-flight row.
        let uplink = FakeUplink::new([QueryResult::Replies(vec![UplinkReply::Payload(
            unknown_ack,
        )])]);
        assert!(matches!(
            gateway.deliver_next(&uplink).await.unwrap(),
            Delivery::Unacked { .. }
        ));
        assert_eq!(gateway.spool.len().await.unwrap(), 1);
        assert_eq!(
            gateway
                .spool
                .next_pending()
                .await
                .unwrap()
                .unwrap()
                .record_id,
            known.record.0
        );
    }

    #[tokio::test]
    async fn deliver_next_is_idle_with_an_empty_spool() {
        let dir = tempfile::tempdir().unwrap();
        let (mut gateway, lines) = gateway(&dir, 10).await;
        let uplink = FakeUplink::new([]);
        assert_eq!(gateway.deliver_next(&uplink).await.unwrap(), Delivery::Idle);
        assert!(uplink.queries().is_empty());
        assert!(lines.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn spool_frame_logs_byte_cap_eviction_reason() {
        let dir = tempfile::tempdir().unwrap();
        let frame_bytes = telemetry_frame(sample(1, 2000)).len();
        let max_bytes = frame_bytes * 2;
        let (mut gateway, lines) = gateway_with_caps(&dir, 10, max_bytes).await;

        for byte in 1..=3u8 {
            gateway
                .spool_frame(&telemetry_frame(sample(byte, 2000)))
                .await
                .unwrap();
        }

        assert_eq!(gateway.spool.len().await.unwrap(), 2);
        assert_eq!(gateway.spool.payload_bytes().await.unwrap(), max_bytes);
        assert_eq!(
            gateway
                .spool
                .next_pending()
                .await
                .unwrap()
                .unwrap()
                .record_id,
            sample(2, 2000).record.0
        );
        assert_eq!(
            *lines.lock().unwrap(),
            vec![
                format!("Spooled node={} record={}", hex(1), hex(1)),
                format!("Spooled node={} record={}", hex(1), hex(2)),
                format!("Spooled node={} record={}", hex(1), hex(3)),
                format!(
                    "Evicted oldest node={} record={} (spool max_bytes={max_bytes})",
                    hex(1),
                    hex(1)
                ),
            ]
        );
    }

    #[tokio::test]
    async fn spool_frame_logs_rejected_oversized_payload() {
        let dir = tempfile::tempdir().unwrap();
        let reading = sample(2, 2001);
        let frame = telemetry_frame(reading);
        let max_bytes = frame.len() - 1;
        let (mut gateway, lines) = gateway_with_caps(&dir, 10, max_bytes).await;

        gateway.spool_frame(&frame).await.unwrap();

        assert_eq!(gateway.spool.len().await.unwrap(), 0);
        assert_eq!(gateway.spool.next_pending().await.unwrap(), None);
        assert_eq!(
            *lines.lock().unwrap(),
            vec![format!(
                "Spool rejected node={} record={}: payload {} bytes exceeds max_bytes={max_bytes}",
                hex(1),
                hex(2),
                frame.len()
            )]
        );
    }

    #[tokio::test]
    async fn startup_compaction_shrinks_wasteful_spool_and_logs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spool.db");
        let payload = vec![0xab; 200];
        let record_id = |index: u32| {
            let mut bytes = [0u8; 16];
            bytes[..4].copy_from_slice(&index.to_be_bytes());
            RecordId(bytes)
        };
        {
            let mut spool = Spool::open(&path, 1_000, DEFAULT_SPOOL_MAX_BYTES)
                .await
                .unwrap();
            for index in 0..500u32 {
                spool
                    .commit(&NODE.0, &record_id(index).0, &payload, 1, 1)
                    .await
                    .unwrap();
            }
            for index in 0..495u32 {
                assert!(spool.delete(&NODE.0, &record_id(index).0).await.unwrap());
            }
            assert_eq!(spool.len().await.unwrap(), 5);
        }

        let mut spool = Spool::open(&path, 1_000, DEFAULT_SPOOL_MAX_BYTES)
            .await
            .unwrap();
        let before = std::fs::metadata(&path).unwrap().len();
        assert!(
            before > 4 * 1_000 + COMPACT_SLACK_BYTES,
            "probe spool should be wasteful: {before} bytes"
        );
        let (log, lines) = recording_logger();
        compact_spool_if_wasteful(&mut spool, &log).await.unwrap();
        let after = std::fs::metadata(&path).unwrap().len();
        assert!(after < before, "before={before} after={after}");
        assert_eq!(
            *lines.lock().unwrap(),
            vec![format!(
                "Compacted spool {} from {before} to {after} bytes",
                path.display()
            )]
        );

        assert_eq!(spool.schema_version().await.unwrap(), spool::SCHEMA_VERSION);
        assert_eq!(spool.len().await.unwrap(), 5);
        assert_eq!(spool.payload_bytes().await.unwrap(), 1_000);
        for index in 495..500u32 {
            let row = spool.next_pending().await.unwrap().expect("kept row");
            assert_eq!(row.record_id, record_id(index).0);
            assert_eq!(row.payload, payload);
            assert!(spool.delete(&NODE.0, &record_id(index).0).await.unwrap());
        }
        assert_eq!(spool.next_pending().await.unwrap(), None);
    }

    #[tokio::test]
    async fn startup_compaction_skips_a_compact_spool() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spool.db");
        let mut spool = Spool::open(&path, 10, DEFAULT_SPOOL_MAX_BYTES)
            .await
            .unwrap();
        spool
            .commit(&NODE.0, &[7; 16], &[0xab; 200], 1, 1)
            .await
            .unwrap();
        let before = std::fs::metadata(&path).unwrap().len();
        let (log, lines) = recording_logger();

        compact_spool_if_wasteful(&mut spool, &log).await.unwrap();

        assert!(lines.lock().unwrap().is_empty());
        assert_eq!(std::fs::metadata(&path).unwrap().len(), before);
        assert_eq!(spool.len().await.unwrap(), 1);
    }
}
