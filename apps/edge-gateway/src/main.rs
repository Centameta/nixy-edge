//! Relays node telemetry through a durable Turso spool and deletes each record
//! only after the fleet server acknowledges its durable commit.

mod spool;

use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use spool::{CommitOutcome, Spool, SpoolError, SpoolRow};
use wire_protocol::{Message, NodeId, RecordId, decode, decode_v2};

/// Zenoh key carrying telemetry samples from nodes.
const NODE_TELEMETRY_KEY: &str = "bench/nodes/telemetry";
/// Zenoh key carrying telemetry queries from the gateway and ack replies from
/// the fleet server.
const TELEMETRY_KEY: &str = "bench/gateway/telemetry";

/// Default spool file when neither `--spool` nor `NIXY_SPOOL_PATH` is set.
const DEFAULT_SPOOL_PATH: &str = "nixy-gateway-spool.db";
/// Default spool row cap when neither `--spool-max-rows` nor
/// `NIXY_SPOOL_MAX_ROWS` is set.
const DEFAULT_SPOOL_MAX_ROWS: usize = 10_000;
const SPOOL_FLAG: &str = "--spool";
const SPOOL_INLINE_FLAG: &str = "--spool=";
const SPOOL_PATH_ENV: &str = "NIXY_SPOOL_PATH";
const SPOOL_MAX_ROWS_FLAG: &str = "--spool-max-rows";
const SPOOL_MAX_ROWS_INLINE_FLAG: &str = "--spool-max-rows=";
const SPOOL_MAX_ROWS_ENV: &str = "NIXY_SPOOL_MAX_ROWS";

/// Timeout for one telemetry query/reply round trip.
const QUERY_TIMEOUT: Duration = Duration::from_secs(2);
/// First retry backoff after an unacknowledged row.
const INITIAL_BACKOFF: Duration = Duration::from_millis(500);
/// Maximum retry backoff.
const MAX_BACKOFF: Duration = Duration::from_millis(5_000);
/// Minimum interval between `Uplink unavailable` log lines.
const UNAVAILABLE_LOG_INTERVAL: Duration = Duration::from_secs(1);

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
}

fn parse_config(
    args: impl IntoIterator<Item = String>,
    env_spool_path: Option<String>,
    env_spool_max_rows: Option<String>,
) -> Result<Config, String> {
    let mut spool_path = None;
    let mut spool_max_rows = None;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        if arg == SPOOL_FLAG {
            let value = args
                .next()
                .ok_or_else(|| format!("{SPOOL_FLAG} requires a spool path"))?;
            if value.is_empty() {
                return Err(format!("{SPOOL_FLAG} requires a non-empty spool path"));
            }
            spool_path = Some(PathBuf::from(value));
        } else if let Some(value) = arg.strip_prefix(SPOOL_INLINE_FLAG) {
            if value.is_empty() {
                return Err(format!("{SPOOL_FLAG} requires a non-empty spool path"));
            }
            spool_path = Some(PathBuf::from(value));
        } else if arg == SPOOL_MAX_ROWS_FLAG {
            let value = args
                .next()
                .ok_or_else(|| format!("{SPOOL_MAX_ROWS_FLAG} requires a row count"))?;
            spool_max_rows = Some(parse_max_rows(&value, SPOOL_MAX_ROWS_FLAG)?);
        } else if let Some(value) = arg.strip_prefix(SPOOL_MAX_ROWS_INLINE_FLAG) {
            spool_max_rows = Some(parse_max_rows(value, SPOOL_MAX_ROWS_FLAG)?);
        } else if arg.starts_with('-') {
            return Err(format!("unknown edge-gateway option: {arg}"));
        } else {
            return Err(format!("unexpected edge-gateway argument: {arg}"));
        }
    }
    let spool_path = spool_path
        .or_else(|| {
            env_spool_path
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| PathBuf::from(DEFAULT_SPOOL_PATH));
    let spool_max_rows = match spool_max_rows {
        Some(rows) => rows,
        None => match env_spool_max_rows.filter(|value| !value.is_empty()) {
            Some(value) => parse_max_rows(&value, SPOOL_MAX_ROWS_ENV)?,
            None => DEFAULT_SPOOL_MAX_ROWS,
        },
    };
    Ok(Config {
        spool_path,
        spool_max_rows,
    })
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

/// Transport used by the gateway state machine to send a stored frame.
trait Uplink {
    /// Sends `payload` on the telemetry key and collects the replies.
    async fn query(&self, payload: &[u8]) -> QueryResult;
}

/// Outcome of one delivery attempt for the lowest-`seq` pending row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Delivery {
    /// The spool has no pending rows.
    Idle,
    /// A matching acknowledgment arrived and the row was deleted.
    Acked,
    /// No matching acknowledgment arrived; the row stays pending and the next
    /// attempt waits `retry_in`.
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
    backoff: Backoff,
    last_unavailable_log: Option<Instant>,
}

impl Gateway {
    fn new(spool: Spool, log: Logger) -> Self {
        Self {
            spool,
            log,
            backoff: Backoff::new(),
            last_unavailable_log: None,
        }
    }

    fn log(&self, line: &str) {
        (self.log)(line);
    }

    /// Decodes a node frame, commits it to the spool, and logs the outcome.
    async fn spool_frame(&mut self, frame: &[u8]) -> Result<(), SpoolError> {
        let received_at_ms = now_unix_ms();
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
                            self.log(&format!(
                                "Evicted oldest node={} record={} (spool max_rows={})",
                                encode_hex(&row.node_id),
                                encode_hex(&row.record_id),
                                self.spool.max_rows(),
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

    /// Takes the lowest-`seq` pending row, queries the uplink, and settles the
    /// row on a matching version-2 acknowledgment.
    ///
    /// A missing, error, malformed, or non-matching reply leaves the row
    /// pending and returns the backoff delay before the next attempt.
    async fn deliver_next(&mut self, uplink: &impl Uplink) -> Result<Delivery, SpoolError> {
        let Some(row) = self.spool.next_pending().await? else {
            return Ok(Delivery::Idle);
        };
        let result = uplink.query(&row.payload).await;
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
            self.backoff.reset();
            self.last_unavailable_log = None;
            Ok(Delivery::Acked)
        } else {
            let pending = self.spool.len().await?;
            let retry_in = self.backoff.current();
            let now = Instant::now();
            let should_log = self
                .last_unavailable_log
                .is_none_or(|last| now.duration_since(last) >= UNAVAILABLE_LOG_INTERVAL);
            if should_log {
                self.log(&format!(
                    "Uplink unavailable for node={} record={}; retrying in {} ms (pending={pending})",
                    encode_hex(&row.node_id),
                    encode_hex(&row.record_id),
                    retry_in.as_millis(),
                ));
                self.last_unavailable_log = Some(now);
            }
            self.backoff.advance();
            Ok(Delivery::Unacked { retry_in })
        }
    }
}

/// Returns `true` when `payload` decodes as a version-2 `Ack` for `node_id`
/// whose `records` list contains `record_id`.
fn ack_matches(payload: &[u8], node_id: &[u8; 16], record_id: &[u8; 16]) -> bool {
    match decode_v2(payload) {
        Ok(Message::Ack(ack)) => {
            ack.node == NodeId(*node_id) && ack.records.as_slice().contains(&RecordId(*record_id))
        }
        _ => false,
    }
}

/// Zenoh-backed uplink that sends one stored telemetry frame per query.
struct ZenohUplink<'a> {
    session: &'a zenoh::Session,
}

impl Uplink for ZenohUplink<'_> {
    async fn query(&self, payload: &[u8]) -> QueryResult {
        let replies = match self
            .session
            .get(TELEMETRY_KEY)
            .payload(payload.to_vec())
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

/// Runs the gateway loop: one task owns the spool and selects over node
/// samples and the retry/drain timer.
async fn run(
    session: zenoh::Session,
    mut gateway: Gateway,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let nodes = session.declare_subscriber(NODE_TELEMETRY_KEY).await?;
    let pending = gateway.spool.len().await?;
    gateway.log(&format!(
        "Relaying node telemetry through durable spool {} (max_rows={}, pending={pending})",
        gateway.spool.path().display(),
        gateway.spool.max_rows(),
    ));
    let uplink = ZenohUplink { session: &session };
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
            () = wait_until(retry_at) => {}
        }
    }
}

#[tokio::main(worker_threads = 1)]
async fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    let config = parse_config(
        std::env::args().skip(1),
        std::env::var(SPOOL_PATH_ENV).ok(),
        std::env::var(SPOOL_MAX_ROWS_ENV).ok(),
    )?;
    let spool = Spool::open(&config.spool_path, config.spool_max_rows).await?;
    let session = zenoh::open(zenoh::Config::from_env()?).await?;
    let log: Logger = Arc::new(|line: &str| eprintln!("{line}"));
    run(session, Gateway::new(spool, log)).await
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
        let (log, lines) = recording_logger();
        let spool = Spool::open(dir.path().join("spool.db"), max_rows)
            .await
            .expect("spool opens");
        (Gateway::new(spool, log), lines)
    }

    /// Fake uplink that replays canned query results and records payloads.
    struct FakeUplink {
        results: StdMutex<VecDeque<QueryResult>>,
        queries: StdMutex<Vec<Vec<u8>>>,
    }

    impl FakeUplink {
        fn new(results: impl IntoIterator<Item = QueryResult>) -> Self {
            Self {
                results: StdMutex::new(results.into_iter().collect()),
                queries: StdMutex::new(Vec::new()),
            }
        }

        fn queries(&self) -> Vec<Vec<u8>> {
            self.queries.lock().unwrap().clone()
        }
    }

    impl Uplink for FakeUplink {
        async fn query(&self, payload: &[u8]) -> QueryResult {
            self.queries.lock().unwrap().push(payload.to_vec());
            self.results
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(QueryResult::Failed)
        }
    }

    #[test]
    fn default_spool_configuration_uses_repository_local_path_and_10k_rows() {
        let config = parse_config(Vec::new(), None, None).unwrap();
        assert_eq!(config.spool_path, PathBuf::from("nixy-gateway-spool.db"));
        assert_eq!(config.spool_max_rows, 10_000);
    }

    #[test]
    fn spool_path_comes_from_flag_or_environment_with_flag_precedence() {
        let from_env = parse_config(Vec::new(), Some("/tmp/env-spool.db".into()), None).unwrap();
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
        )
        .unwrap();
        assert_eq!(from_flag.spool_path, PathBuf::from("/tmp/flag-spool.db"));
        assert_eq!(from_flag.spool_max_rows, 5);

        let inline = parse_config(["--spool=/tmp/inline.db".to_string()], None, None).unwrap();
        assert_eq!(inline.spool_path, PathBuf::from("/tmp/inline.db"));

        let empty_env = parse_config(Vec::new(), Some(String::new()), None).unwrap();
        assert_eq!(empty_env.spool_path, PathBuf::from(DEFAULT_SPOOL_PATH));

        assert!(parse_config(["--spool".to_string()], None, None).is_err());
        assert!(parse_config(["--spool=".to_string()], None, None).is_err());
        assert!(parse_config(["--spool".to_string(), String::new()], None, None).is_err());
    }

    #[test]
    fn spool_max_rows_comes_from_flag_or_environment_with_flag_precedence() {
        let from_env = parse_config(Vec::new(), None, Some("42".into())).unwrap();
        assert_eq!(from_env.spool_max_rows, 42);

        let from_flag = parse_config(
            ["--spool-max-rows".to_string(), "7".to_string()],
            None,
            Some("42".into()),
        )
        .unwrap();
        assert_eq!(from_flag.spool_max_rows, 7);

        let inline = parse_config(["--spool-max-rows=9".to_string()], None, None).unwrap();
        assert_eq!(inline.spool_max_rows, 9);

        let empty_env = parse_config(Vec::new(), None, Some(String::new())).unwrap();
        assert_eq!(empty_env.spool_max_rows, DEFAULT_SPOOL_MAX_ROWS);

        for args in [
            vec!["--spool-max-rows".to_string()],
            vec!["--spool-max-rows".to_string(), "0".to_string()],
            vec!["--spool-max-rows=0".to_string()],
            vec!["--spool-max-rows".to_string(), "abc".to_string()],
            vec!["--spool-max-rows=".to_string()],
        ] {
            assert!(parse_config(args.clone(), None, None).is_err(), "{args:?}");
        }
        assert!(parse_config(Vec::new(), None, Some("0".into())).is_err());
        assert!(parse_config(Vec::new(), None, Some("abc".into())).is_err());
    }

    #[test]
    fn unknown_flags_and_positional_arguments_are_rejected() {
        let error = parse_config(["--bogus".to_string()], None, None).unwrap_err();
        assert!(
            error.contains("unknown edge-gateway option: --bogus"),
            "error was: {error}"
        );

        let error = parse_config(["positional".to_string()], None, None).unwrap_err();
        assert!(
            error.contains("unexpected edge-gateway argument: positional"),
            "error was: {error}"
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
}
