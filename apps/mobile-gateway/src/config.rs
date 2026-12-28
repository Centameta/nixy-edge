//! Config request queue and reconciliation for `mobile-gateway` (M3-7).
//!
//! Pending `config_requests` rows are submitted oldest-first on Zenoh
//! `bench/gateway/config` as JSON schema 1 envelopes. Replies reconcile the
//! request: `accepted` marks it `accepted`, `conflict` marks it
//! `rejected_stale` and refreshes `config_state` from the reply snapshot
//! without ever auto-incrementing or resubmitting, and `invalid` marks it
//! `invalid`, each with the server detail. Timeouts, missing or malformed
//! replies, and `error` replies leave the row `pending` and retry with
//! exponential backoff, logging a rate-limited pending line. Pending rows
//! survive restarts and resume from the store when the process starts.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use crate::SharedStore;
use crate::hex;
use crate::now_unix_ms;
use crate::store::{ConfigRequestRow, ConfigRequestState, Logger, StoreError};
use crate::uplink::{Backoff, QUERY_TIMEOUT, UNAVAILABLE_LOG_INTERVAL, UplinkStatus};

/// Zenoh key the fleet server serves config control queries on.
pub const GATEWAY_CONFIG_KEY: &str = "bench/gateway/config";

/// Schema version of the config control request and reply envelopes.
pub const CONFIG_SCHEMA: u32 = 1;

/// JSON request envelope sent on `bench/gateway/config` (schema 1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigRequestEnvelope {
    /// Envelope schema version; always [`CONFIG_SCHEMA`].
    pub schema: u32,
    /// Target node id (16 bytes, serialized as 16 integers).
    pub node: [u8; 16],
    /// Desired revision the request was based on.
    pub base_revision: u32,
    /// Requested revision, greater than zero.
    pub revision: u32,
    /// Requested reporting interval in milliseconds, greater than zero.
    pub interval_ms: u32,
}

impl ConfigRequestEnvelope {
    /// Builds the schema 1 envelope for a stored `pending` request row.
    ///
    /// # Errors
    ///
    /// Returns a detail string when a stored value cannot be represented as
    /// `u32`; such a row can never be accepted by the server.
    pub fn from_row(row: &ConfigRequestRow) -> Result<Self, String> {
        let base_revision = u32::try_from(row.base_revision)
            .map_err(|_| format!("base_revision {} is out of range", row.base_revision))?;
        let revision = u32::try_from(row.revision)
            .map_err(|_| format!("revision {} is out of range", row.revision))?;
        let interval_ms = u32::try_from(row.interval_ms)
            .map_err(|_| format!("interval_ms {} is out of range", row.interval_ms))?;
        Ok(Self {
            schema: CONFIG_SCHEMA,
            node: row.node_id,
            base_revision,
            revision,
            interval_ms,
        })
    }
}

/// Desired or applied revision/interval snapshot in a config reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigSnapshot {
    /// Revision number (greater than zero).
    pub revision: u32,
    /// Reporting interval in milliseconds (greater than zero).
    pub interval_ms: u32,
}

/// Outcome word in a `bench/gateway/config` reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConfigOutcome {
    /// The server committed the desired config and published it.
    Accepted,
    /// The compare-and-swap rejected the request; the snapshot is current.
    Conflict,
    /// The server rejected the request as malformed or out of range.
    Invalid,
    /// The server hit a storage failure; the request stays pending.
    Error,
}

impl ConfigOutcome {
    /// Returns the lowercase outcome word used in log lines.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Conflict => "conflict",
            Self::Invalid => "invalid",
            Self::Error => "error",
        }
    }
}

/// Parsed `bench/gateway/config` reply (schema 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigReply {
    /// Outcome word reported by the server.
    pub outcome: ConfigOutcome,
    /// Server's current desired config snapshot, if any.
    pub desired: Option<ConfigSnapshot>,
    /// Server's current applied config snapshot, if any.
    pub applied: Option<ConfigSnapshot>,
    /// Human-readable server detail stored with a terminal request state.
    pub detail: String,
}

/// Wire shape of a reply before schema and snapshot validation.
#[derive(Debug, Deserialize)]
struct WireConfigReply {
    schema: u32,
    outcome: ConfigOutcome,
    #[serde(default)]
    desired: Option<ConfigSnapshot>,
    #[serde(default)]
    applied: Option<ConfigSnapshot>,
    detail: String,
}

/// Parses one `bench/gateway/config` reply payload.
///
/// Returns `None` for malformed JSON, a schema other than [`CONFIG_SCHEMA`],
/// an unknown outcome, a missing detail, or a snapshot with a zero revision
/// or interval; such a payload is treated like no reply at all.
pub fn parse_config_reply(payload: &[u8]) -> Option<ConfigReply> {
    let reply: WireConfigReply = serde_json::from_slice(payload).ok()?;
    if reply.schema != CONFIG_SCHEMA {
        return None;
    }
    for snapshot in [reply.desired, reply.applied].into_iter().flatten() {
        if snapshot.revision == 0 || snapshot.interval_ms == 0 {
            return None;
        }
    }
    Some(ConfigReply {
        outcome: reply.outcome,
        desired: reply.desired,
        applied: reply.applied,
        detail: reply.detail,
    })
}

/// One reply payload from a `bench/gateway/config` query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigReplyPayload {
    /// A JSON payload expected to parse as a schema 1 reply.
    Payload(Vec<u8>),
    /// The server returned an error reply.
    Error,
}

/// Outcome of one `bench/gateway/config` query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigQueryResult {
    /// The query completed and yielded these replies (possibly none).
    Replies(Vec<ConfigReplyPayload>),
    /// The query could not be issued (transport error).
    Failed,
}

/// Transport used by the config queue to submit one request envelope.
pub trait ConfigTransport {
    /// Sends `payload` on `bench/gateway/config` and collects the replies.
    async fn query(&self, payload: &[u8]) -> ConfigQueryResult;
}

/// Production [`ConfigTransport`]: one Zenoh query on `bench/gateway/config`.
pub struct ZenohConfigTransport<'a> {
    session: &'a zenoh::Session,
}

impl<'a> ZenohConfigTransport<'a> {
    /// Wraps a Zenoh session as a config control transport.
    pub fn new(session: &'a zenoh::Session) -> Self {
        Self { session }
    }
}

impl ConfigTransport for ZenohConfigTransport<'_> {
    async fn query(&self, payload: &[u8]) -> ConfigQueryResult {
        let replies = match self
            .session
            .get(GATEWAY_CONFIG_KEY)
            .payload(payload.to_vec())
            .timeout(QUERY_TIMEOUT)
            .await
        {
            Ok(replies) => replies,
            Err(_) => return ConfigQueryResult::Failed,
        };
        let mut collected = Vec::new();
        while let Ok(reply) = replies.recv_async().await {
            match reply.result() {
                Ok(sample) => collected.push(ConfigReplyPayload::Payload(
                    sample.payload().to_bytes().to_vec(),
                )),
                Err(_) => collected.push(ConfigReplyPayload::Error),
            }
        }
        ConfigQueryResult::Replies(collected)
    }
}

/// Outcome of one config request submission attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigDelivery {
    /// No pending request to submit.
    Idle,
    /// The oldest pending request reached a terminal state.
    Resolved {
        /// Server outcome word recorded for the request.
        outcome: ConfigOutcome,
    },
    /// The oldest pending request is still pending; retry after `retry_in`.
    Pending {
        /// Delay before the next submission attempt.
        retry_in: Duration,
    },
}

/// Runtime state of the config request queue: shared store, per-attempt
/// backoff, and the uplink freshness tracker shared with telemetry acks.
pub struct ConfigQueue {
    store: SharedStore,
    log: Logger,
    backoff: Backoff,
    last_pending_log: Option<Instant>,
    uplink_status: Arc<UplinkStatus>,
}

impl ConfigQueue {
    /// Builds the config queue over the store shared with the HTTP API and
    /// the uplink freshness state updated by successful server replies.
    pub fn with_shared(store: SharedStore, log: Logger, uplink_status: Arc<UplinkStatus>) -> Self {
        Self {
            store,
            log,
            backoff: Backoff::new(),
            last_pending_log: None,
            uplink_status,
        }
    }

    /// Submits the oldest pending config request, reconciles the reply, and
    /// returns what happened.
    ///
    /// `accepted`, `conflict`, and `invalid` replies move the request to a
    /// terminal state with the server detail (`conflict` -> `rejected_stale`)
    /// and log `Config request node=<hex> base=<b> revision=<r> outcome=...`;
    /// `accepted` and `conflict` replies also refresh `config_state` from the
    /// reply snapshot. `error` replies, timeouts, missing replies, and
    /// malformed replies leave the request `pending` and retry with backoff,
    /// logging a rate-limited `Config request pending ...` line.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when reading or updating the store fails.
    pub async fn deliver_next(
        &mut self,
        transport: &impl ConfigTransport,
        now: Instant,
    ) -> Result<ConfigDelivery, StoreError> {
        let pending = {
            let store = self.store.lock().await;
            store.pending_config_requests().await?
        };
        let Some(row) = pending.first() else {
            return Ok(ConfigDelivery::Idle);
        };
        let envelope = match ConfigRequestEnvelope::from_row(row) {
            Ok(envelope) => envelope,
            Err(detail) => {
                self.resolve(
                    row,
                    ConfigRequestState::Invalid,
                    &detail,
                    ConfigOutcome::Invalid,
                )
                .await?;
                return Ok(ConfigDelivery::Resolved {
                    outcome: ConfigOutcome::Invalid,
                });
            }
        };
        let payload = match serde_json::to_vec(&envelope) {
            Ok(payload) => payload,
            Err(_) => return Ok(self.record_pending(row, now)),
        };
        let result = transport.query(&payload).await;
        let reply = match &result {
            ConfigQueryResult::Replies(replies) => replies.iter().find_map(|reply| match reply {
                ConfigReplyPayload::Payload(bytes) => parse_config_reply(bytes),
                ConfigReplyPayload::Error => None,
            }),
            ConfigQueryResult::Failed => None,
        };
        let Some(reply) = reply else {
            return Ok(self.record_pending(row, now));
        };
        self.uplink_status.mark_reply(now);
        match reply.outcome {
            ConfigOutcome::Accepted => {
                self.apply_snapshot(row, &reply).await?;
                self.resolve(
                    row,
                    ConfigRequestState::Accepted,
                    &reply.detail,
                    ConfigOutcome::Accepted,
                )
                .await?;
            }
            ConfigOutcome::Conflict => {
                self.apply_snapshot(row, &reply).await?;
                self.resolve(
                    row,
                    ConfigRequestState::RejectedStale,
                    &reply.detail,
                    ConfigOutcome::Conflict,
                )
                .await?;
            }
            ConfigOutcome::Invalid => {
                self.resolve(
                    row,
                    ConfigRequestState::Invalid,
                    &reply.detail,
                    ConfigOutcome::Invalid,
                )
                .await?;
            }
            ConfigOutcome::Error => return Ok(self.record_pending(row, now)),
        }
        Ok(ConfigDelivery::Resolved {
            outcome: reply.outcome,
        })
    }

    /// Refreshes `config_state` from a reply's desired and applied snapshots.
    async fn apply_snapshot(
        &mut self,
        row: &ConfigRequestRow,
        reply: &ConfigReply,
    ) -> Result<(), StoreError> {
        let mut store = self.store.lock().await;
        let now = now_unix_ms();
        if let Some(desired) = reply.desired {
            store
                .record_desired_config(
                    &row.node_id,
                    i64::from(desired.revision),
                    i64::from(desired.interval_ms),
                    now,
                )
                .await?;
        }
        if let Some(applied) = reply.applied {
            store
                .record_applied_config(
                    &row.node_id,
                    i64::from(applied.revision),
                    i64::from(applied.interval_ms),
                    now,
                )
                .await?;
        }
        Ok(())
    }

    /// Moves a request to a terminal state, logging the outcome line and
    /// resetting the retry backoff.
    async fn resolve(
        &mut self,
        row: &ConfigRequestRow,
        state: ConfigRequestState,
        detail: &str,
        outcome: ConfigOutcome,
    ) -> Result<(), StoreError> {
        let updated = {
            let mut store = self.store.lock().await;
            store
                .update_config_request(row.id, state, detail, now_unix_ms())
                .await?
        };
        if updated {
            (self.log)(&format!(
                "Config request node={} base={} revision={} outcome={}",
                hex(&row.node_id),
                row.base_revision,
                row.revision,
                outcome.as_str()
            ));
            self.backoff.reset();
            self.last_pending_log = None;
        }
        Ok(())
    }

    /// Leaves a request pending, logs a rate-limited pending line, advances
    /// the backoff, and returns the retry delay.
    fn record_pending(&mut self, row: &ConfigRequestRow, now: Instant) -> ConfigDelivery {
        let retry_in = self.backoff.current();
        let should_log = self
            .last_pending_log
            .is_none_or(|last| now.saturating_duration_since(last) >= UNAVAILABLE_LOG_INTERVAL);
        if should_log {
            (self.log)(&format!(
                "Config request pending node={} base={} revision={}; retrying in {} ms",
                hex(&row.node_id),
                row.base_revision,
                row.revision,
                retry_in.as_millis()
            ));
            self.last_pending_log = Some(now);
        }
        self.backoff.advance();
        ConfigDelivery::Pending { retry_in }
    }
}

/// Runs the config request queue until the process exits.
///
/// Pending requests are submitted oldest-first. Terminal replies advance the
/// queue immediately; a failed attempt sleeps for the backoff delay; an idle
/// queue waits for `wake` (a new request queued through the HTTP API).
///
/// # Errors
///
/// Returns [`StoreError`] when reading or updating the store fails.
pub async fn run_queue(
    transport: &impl ConfigTransport,
    queue: &mut ConfigQueue,
    wake: &Notify,
) -> Result<(), StoreError> {
    loop {
        let mut retry_at: Option<Instant> = None;
        loop {
            match queue.deliver_next(transport, Instant::now()).await? {
                ConfigDelivery::Idle => break,
                ConfigDelivery::Resolved { .. } => continue,
                ConfigDelivery::Pending { retry_in } => {
                    retry_at = Some(Instant::now() + retry_in);
                    break;
                }
            }
        }
        match retry_at {
            Some(deadline) => crate::wait_until(Some(deadline)).await,
            None => wake.notified().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Store, StoreCaps};
    use std::collections::VecDeque;
    use std::sync::Mutex as StdMutex;
    use tokio::sync::Mutex;

    const NODE: [u8; 16] = [1; 16];
    const OTHER: [u8; 16] = [2; 16];
    const NODE_HEX: &str = "01010101010101010101010101010101";
    const OTHER_HEX: &str = "02020202020202020202020202020202";

    type RecordedConfigQuery = (String, Vec<u8>);

    #[derive(Clone)]
    struct FakeConfigTransport {
        results: Arc<StdMutex<VecDeque<ConfigQueryResult>>>,
        queries: Arc<StdMutex<Vec<RecordedConfigQuery>>>,
    }

    impl FakeConfigTransport {
        fn new(results: Vec<ConfigQueryResult>) -> Self {
            Self {
                results: Arc::new(StdMutex::new(VecDeque::from(results))),
                queries: Arc::new(StdMutex::new(Vec::new())),
            }
        }

        fn queries(&self) -> Vec<RecordedConfigQuery> {
            self.queries.lock().unwrap().clone()
        }
    }

    impl ConfigTransport for FakeConfigTransport {
        async fn query(&self, payload: &[u8]) -> ConfigQueryResult {
            self.queries
                .lock()
                .unwrap()
                .push((GATEWAY_CONFIG_KEY.to_string(), payload.to_vec()));
            self.results
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(ConfigQueryResult::Failed)
        }
    }

    fn log_capture() -> (Logger, Arc<StdMutex<Vec<String>>>) {
        let lines = Arc::new(StdMutex::new(Vec::new()));
        let value = lines.clone();
        (
            Arc::new(move |line| value.lock().unwrap().push(line.to_string())),
            lines,
        )
    }

    fn temp_store() -> tempfile::TempDir {
        tempfile::TempDir::new().expect("temp dir")
    }

    async fn open_store(dir: &tempfile::TempDir) -> Store {
        let (log, _lines) = log_capture();
        Store::open(dir.path().join("mobile.db"), StoreCaps::default(), log)
            .await
            .expect("store opens")
    }

    fn shared(store: Store) -> SharedStore {
        Arc::new(Mutex::new(store))
    }

    fn make_queue(store: &SharedStore, log: Logger) -> (ConfigQueue, Arc<UplinkStatus>) {
        let uplink_status = Arc::new(UplinkStatus::new());
        (
            ConfigQueue::with_shared(Arc::clone(store), log, Arc::clone(&uplink_status)),
            uplink_status,
        )
    }

    async fn insert_request(
        store: &SharedStore,
        node: [u8; 16],
        base_revision: i64,
        revision: i64,
        interval_ms: i64,
        created_at_ms: i64,
    ) -> ConfigRequestRow {
        store
            .lock()
            .await
            .insert_config_request(&node, base_revision, revision, interval_ms, created_at_ms)
            .await
            .expect("insert config request")
    }

    fn reply(
        outcome: &str,
        desired: Option<(u32, u32)>,
        applied: Option<(u32, u32)>,
        detail: &str,
    ) -> Vec<u8> {
        let snapshot = |pair: Option<(u32, u32)>| match pair {
            Some((revision, interval_ms)) => {
                serde_json::json!({"revision": revision, "interval_ms": interval_ms})
            }
            None => serde_json::Value::Null,
        };
        serde_json::to_vec(&serde_json::json!({
            "schema": CONFIG_SCHEMA,
            "outcome": outcome,
            "desired": snapshot(desired),
            "applied": snapshot(applied),
            "detail": detail,
        }))
        .expect("reply json")
    }

    fn payload_reply(
        outcome: &str,
        desired: Option<(u32, u32)>,
        applied: Option<(u32, u32)>,
        detail: &str,
    ) -> ConfigReplyPayload {
        ConfigReplyPayload::Payload(reply(outcome, desired, applied, detail))
    }

    fn replies(reply: ConfigReplyPayload) -> ConfigQueryResult {
        ConfigQueryResult::Replies(vec![reply])
    }

    fn envelope_bytes(
        node: [u8; 16],
        base_revision: u32,
        revision: u32,
        interval_ms: u32,
    ) -> Vec<u8> {
        serde_json::to_vec(&ConfigRequestEnvelope {
            schema: CONFIG_SCHEMA,
            node,
            base_revision,
            revision,
            interval_ms,
        })
        .expect("envelope json")
    }

    async fn wait_for_state(store: &SharedStore, id: i64, expected: ConfigRequestState) {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let rows = store
                .lock()
                .await
                .config_requests()
                .await
                .expect("config requests");
            if rows.iter().any(|row| row.id == id && row.state == expected) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "request {id} did not reach {expected:?}: {rows:?}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn envelope_serializes_schema_one_request_json() {
        let dir = temp_store();
        let store = shared(open_store(&dir).await);
        let row = insert_request(&store, NODE, 2, 3, 250, 1_000).await;
        let envelope = ConfigRequestEnvelope::from_row(&row).expect("envelope");
        assert_eq!(envelope.schema, 1);
        assert_eq!(envelope.node, NODE);
        assert_eq!(envelope.base_revision, 2);
        assert_eq!(envelope.revision, 3);
        assert_eq!(envelope.interval_ms, 250);

        let value = serde_json::to_value(&envelope).expect("json");
        assert_eq!(
            value,
            serde_json::json!({
                "schema": 1,
                "node": NODE.to_vec(),
                "base_revision": 2,
                "revision": 3,
                "interval_ms": 250,
            })
        );
        let parsed: ConfigRequestEnvelope = serde_json::from_value(value).expect("round trip");
        assert_eq!(parsed, envelope);
    }

    #[test]
    fn reply_parsing_accepts_all_outcomes_with_snapshots() {
        // Exact fleet-server accepted wire string.
        let raw = br#"{"schema":1,"outcome":"accepted","desired":{"revision":2,"interval_ms":200},"applied":{"revision":1,"interval_ms":1000},"detail":"desired config accepted"}"#;
        let accepted = parse_config_reply(raw).expect("accepted reply");
        assert_eq!(accepted.outcome, ConfigOutcome::Accepted);
        assert_eq!(
            accepted.desired,
            Some(ConfigSnapshot {
                revision: 2,
                interval_ms: 200,
            })
        );
        assert_eq!(
            accepted.applied,
            Some(ConfigSnapshot {
                revision: 1,
                interval_ms: 1000,
            })
        );
        assert_eq!(accepted.detail, "desired config accepted");

        let conflict = parse_config_reply(&reply(
            "conflict",
            Some((4, 200)),
            Some((4, 200)),
            "base revision 2 does not match current desired revision 4",
        ))
        .expect("conflict reply");
        assert_eq!(conflict.outcome, ConfigOutcome::Conflict);
        assert_eq!(conflict.desired.unwrap().revision, 4);
        assert_eq!(conflict.applied.unwrap().revision, 4);
        assert_eq!(
            conflict.detail,
            "base revision 2 does not match current desired revision 4"
        );

        let invalid = parse_config_reply(&reply("invalid", None, None, "unsupported schema: 2"))
            .expect("invalid reply");
        assert_eq!(invalid.outcome, ConfigOutcome::Invalid);
        assert_eq!(invalid.desired, None);
        assert_eq!(invalid.applied, None);
        assert_eq!(invalid.detail, "unsupported schema: 2");

        let error = parse_config_reply(&reply(
            "error",
            Some((2, 500)),
            None,
            "storage error: disk full",
        ))
        .expect("error reply");
        assert_eq!(error.outcome, ConfigOutcome::Error);
        assert_eq!(error.desired.unwrap().revision, 2);
        assert_eq!(error.applied, None);
        assert_eq!(error.detail, "storage error: disk full");
    }

    #[test]
    fn reply_parsing_rejects_malformed_and_unsupported_payloads() {
        let bad: &[&[u8]] = &[
            b"",
            b"not json",
            br#"{"schema":1,"outcome":"accepted""#,
            br#"{"schema":2,"outcome":"accepted","desired":null,"applied":null,"detail":"x"}"#,
            br#"{"outcome":"accepted","desired":null,"applied":null,"detail":"x"}"#,
            br#"{"schema":1,"outcome":"bogus","desired":null,"applied":null,"detail":"x"}"#,
            br#"{"schema":1,"outcome":"accepted","desired":null,"applied":null}"#,
            br#"{"schema":1,"outcome":"accepted","desired":{"revision":0,"interval_ms":200},"applied":null,"detail":"x"}"#,
            br#"{"schema":1,"outcome":"accepted","desired":{"revision":2,"interval_ms":0},"applied":null,"detail":"x"}"#,
            br#"{"schema":1,"outcome":"accepted","desired":[],"applied":null,"detail":"x"}"#,
            b"[]",
            b"null",
        ];
        for payload in bad {
            assert!(
                parse_config_reply(payload).is_none(),
                "payload should be rejected: {:?}",
                String::from_utf8_lossy(payload)
            );
        }

        // Unknown extra fields within schema 1 are tolerated.
        let with_extra = br#"{"schema":1,"outcome":"invalid","desired":null,"applied":null,"detail":"bad","extra":true}"#;
        assert_eq!(
            parse_config_reply(with_extra)
                .expect("extra field tolerated")
                .outcome,
            ConfigOutcome::Invalid
        );
    }

    #[tokio::test]
    async fn accepted_marks_request_accepted_and_updates_config_cache() {
        let dir = temp_store();
        let store = shared(open_store(&dir).await);
        {
            let mut guard = store.lock().await;
            guard
                .record_desired_config(&NODE, 2, 500, 10)
                .await
                .expect("cached desired");
            guard
                .record_applied_config(&NODE, 1, 1000, 11)
                .await
                .expect("cached applied");
        }
        let row = insert_request(&store, NODE, 2, 3, 250, 1_000).await;
        let (log, lines) = log_capture();
        let (mut queue, uplink) = make_queue(&store, log);
        let t0 = Instant::now();
        let transport = FakeConfigTransport::new(vec![replies(payload_reply(
            "accepted",
            Some((3, 250)),
            Some((1, 1000)),
            "desired config accepted",
        ))]);

        assert_eq!(
            queue.deliver_next(&transport, t0).await.expect("deliver"),
            ConfigDelivery::Resolved {
                outcome: ConfigOutcome::Accepted
            }
        );

        let queries = transport.queries();
        assert_eq!(queries.len(), 1);
        assert_eq!(queries[0].0, GATEWAY_CONFIG_KEY);
        assert_eq!(
            queries[0].1,
            envelope_bytes(NODE, 2, 3, 250),
            "query payload is the schema 1 envelope"
        );
        let sent: ConfigRequestEnvelope =
            serde_json::from_slice(&queries[0].1).expect("envelope parses");
        assert_eq!(sent.node, NODE);
        assert_eq!(sent.base_revision, 2);
        assert_eq!(sent.revision, 3);
        assert_eq!(sent.interval_ms, 250);

        let rows = store.lock().await.config_requests().await.expect("rows");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, row.id);
        assert_eq!(rows[0].state, ConfigRequestState::Accepted);
        assert_eq!(rows[0].detail, "desired config accepted");
        assert!(rows[0].updated_at_ms >= rows[0].created_at_ms);
        assert!(
            store
                .lock()
                .await
                .pending_config_requests()
                .await
                .expect("pending")
                .is_empty()
        );

        let state = store
            .lock()
            .await
            .config_state_for(&NODE)
            .await
            .expect("config state")
            .expect("row");
        assert_eq!(state.desired_revision, Some(3));
        assert_eq!(state.desired_interval_ms, Some(250));
        assert_eq!(state.applied_revision, Some(1));
        assert_eq!(state.applied_interval_ms, Some(1000));

        assert_eq!(uplink.label(t0), "online");
        let lines = lines.lock().unwrap().clone();
        assert!(
            lines
                .iter()
                .any(|line| line
                    == "Config request node=01010101010101010101010101010101 base=2 revision=3 outcome=accepted"),
            "{lines:?}"
        );

        // Terminal: no resubmission.
        assert_eq!(
            queue
                .deliver_next(&transport, t0 + Duration::from_secs(1))
                .await
                .expect("deliver"),
            ConfigDelivery::Idle
        );
        assert_eq!(transport.queries().len(), 1);
    }

    #[tokio::test]
    async fn conflict_marks_rejected_stale_updates_snapshot_and_never_retries() {
        let dir = temp_store();
        let store = shared(open_store(&dir).await);
        {
            let mut guard = store.lock().await;
            guard
                .record_desired_config(&NODE, 2, 500, 10)
                .await
                .expect("cached desired");
            guard
                .record_applied_config(&NODE, 2, 500, 11)
                .await
                .expect("cached applied");
        }
        let row = insert_request(&store, NODE, 2, 3, 250, 1_000).await;
        let (log, lines) = log_capture();
        let (mut queue, uplink) = make_queue(&store, log);
        let t0 = Instant::now();
        let detail = "base revision 2 does not match current desired revision 4";
        let transport = FakeConfigTransport::new(vec![
            replies(payload_reply(
                "conflict",
                Some((4, 200)),
                Some((4, 200)),
                detail,
            )),
            replies(payload_reply(
                "accepted",
                Some((4, 200)),
                None,
                "must not be submitted",
            )),
        ]);

        assert_eq!(
            queue.deliver_next(&transport, t0).await.expect("deliver"),
            ConfigDelivery::Resolved {
                outcome: ConfigOutcome::Conflict
            }
        );

        let rows = store.lock().await.config_requests().await.expect("rows");
        assert_eq!(rows.len(), 1, "conflict never inserts a new request");
        assert_eq!(rows[0].id, row.id);
        assert_eq!(rows[0].state, ConfigRequestState::RejectedStale);
        assert_eq!(rows[0].detail, detail);
        assert_eq!(
            (rows[0].base_revision, rows[0].revision, rows[0].interval_ms),
            (2, 3, 250),
            "conflict never auto-increments the request"
        );

        let state = store
            .lock()
            .await
            .config_state_for(&NODE)
            .await
            .expect("config state")
            .expect("row");
        assert_eq!(
            (state.desired_revision, state.desired_interval_ms),
            (Some(4), Some(200))
        );
        assert_eq!(
            (state.applied_revision, state.applied_interval_ms),
            (Some(4), Some(200))
        );

        assert!(
            store
                .lock()
                .await
                .pending_config_requests()
                .await
                .expect("pending")
                .is_empty()
        );
        assert_eq!(
            queue
                .deliver_next(&transport, t0 + Duration::from_secs(1))
                .await
                .expect("deliver"),
            ConfigDelivery::Idle
        );
        assert_eq!(transport.queries().len(), 1, "conflict is never retried");
        assert_eq!(store.lock().await.config_requests().await.unwrap().len(), 1);
        assert_eq!(uplink.label(t0), "online");
        let lines = lines.lock().unwrap().clone();
        assert!(
            lines
                .iter()
                .any(|line| line
                    == "Config request node=01010101010101010101010101010101 base=2 revision=3 outcome=conflict"),
            "{lines:?}"
        );
    }

    #[tokio::test]
    async fn invalid_reply_marks_request_invalid_without_touching_config_cache() {
        let dir = temp_store();
        let store = shared(open_store(&dir).await);
        let row = insert_request(&store, NODE, 2, 3, 250, 1_000).await;
        let (log, lines) = log_capture();
        let (mut queue, _uplink) = make_queue(&store, log);
        let t0 = Instant::now();
        let detail = "revision must be greater than zero";
        let transport =
            FakeConfigTransport::new(vec![replies(payload_reply("invalid", None, None, detail))]);

        assert_eq!(
            queue.deliver_next(&transport, t0).await.expect("deliver"),
            ConfigDelivery::Resolved {
                outcome: ConfigOutcome::Invalid
            }
        );

        let rows = store.lock().await.config_requests().await.expect("rows");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, row.id);
        assert_eq!(rows[0].state, ConfigRequestState::Invalid);
        assert_eq!(rows[0].detail, detail);
        assert!(
            store
                .lock()
                .await
                .pending_config_requests()
                .await
                .expect("pending")
                .is_empty()
        );
        assert!(
            store
                .lock()
                .await
                .config_state_for(&NODE)
                .await
                .expect("config state")
                .is_none()
        );
        assert_eq!(
            queue
                .deliver_next(&transport, t0 + Duration::from_secs(1))
                .await
                .expect("deliver"),
            ConfigDelivery::Idle
        );
        assert_eq!(transport.queries().len(), 1);
        let lines = lines.lock().unwrap().clone();
        assert!(
            lines
                .iter()
                .any(|line| line
                    == "Config request node=01010101010101010101010101010101 base=2 revision=3 outcome=invalid"),
            "{lines:?}"
        );
    }

    #[tokio::test]
    async fn error_reply_keeps_request_pending_and_retries_with_backoff() {
        let dir = temp_store();
        let store = shared(open_store(&dir).await);
        insert_request(&store, NODE, 2, 3, 250, 1_000).await;
        let (log, lines) = log_capture();
        let (mut queue, uplink) = make_queue(&store, log);
        let t0 = Instant::now();
        let error = || {
            replies(payload_reply(
                "error",
                Some((2, 500)),
                None,
                "storage error: disk full",
            ))
        };
        let transport = FakeConfigTransport::new(vec![
            error(),
            error(),
            error(),
            error(),
            error(),
            replies(payload_reply(
                "accepted",
                Some((3, 250)),
                None,
                "desired config accepted",
            )),
        ]);

        let attempts = [
            (t0, Duration::from_millis(500)),
            (t0 + Duration::from_millis(300), Duration::from_secs(1)),
            (t0 + Duration::from_secs(2), Duration::from_secs(2)),
            (t0 + Duration::from_secs(6), Duration::from_secs(4)),
            (t0 + Duration::from_secs(11), Duration::from_secs(5)),
        ];
        for (at, expected) in attempts {
            assert_eq!(
                queue.deliver_next(&transport, at).await.expect("deliver"),
                ConfigDelivery::Pending { retry_in: expected }
            );
            let rows = store.lock().await.config_requests().await.expect("rows");
            assert_eq!(rows[0].state, ConfigRequestState::Pending);
            assert_eq!(rows[0].detail, "");
            assert!(
                store
                    .lock()
                    .await
                    .config_state_for(&NODE)
                    .await
                    .expect("config state")
                    .is_none(),
                "error replies do not update the config cache"
            );
        }
        assert_eq!(uplink.label(t0), "online");

        assert_eq!(
            queue
                .deliver_next(&transport, t0 + Duration::from_secs(16))
                .await
                .expect("deliver"),
            ConfigDelivery::Resolved {
                outcome: ConfigOutcome::Accepted
            }
        );
        assert_eq!(transport.queries().len(), 6);
        let lines = lines.lock().unwrap().clone();
        let pending_lines: Vec<_> = lines
            .iter()
            .filter(|line| line.starts_with("Config request pending "))
            .collect();
        assert_eq!(pending_lines.len(), 4, "{lines:?}");
        assert_eq!(
            pending_lines[0],
            "Config request pending node=01010101010101010101010101010101 base=2 revision=3; retrying in 500 ms"
        );
        assert_eq!(
            pending_lines[1],
            "Config request pending node=01010101010101010101010101010101 base=2 revision=3; retrying in 2000 ms"
        );
        assert_eq!(
            pending_lines[2],
            "Config request pending node=01010101010101010101010101010101 base=2 revision=3; retrying in 4000 ms"
        );
        assert_eq!(
            pending_lines[3],
            "Config request pending node=01010101010101010101010101010101 base=2 revision=3; retrying in 5000 ms"
        );
        assert!(lines.iter().any(|line| line
            == "Config request node=01010101010101010101010101010101 base=2 revision=3 outcome=accepted"));
    }

    #[tokio::test]
    async fn timeout_missing_malformed_and_failed_replies_keep_pending_and_backoff() {
        let dir = temp_store();
        let store = shared(open_store(&dir).await);
        insert_request(&store, NODE, 0, 1, 500, 1_000).await;
        let (log, lines) = log_capture();
        let (mut queue, uplink) = make_queue(&store, log);
        let t0 = Instant::now();
        let transport = FakeConfigTransport::new(vec![
            // No reply at all (query timed out with zero replies).
            ConfigQueryResult::Replies(vec![]),
            // Error reply from the queryable.
            ConfigQueryResult::Replies(vec![ConfigReplyPayload::Error]),
            // Query could not be issued / timed out.
            ConfigQueryResult::Failed,
            // Malformed JSON.
            ConfigQueryResult::Replies(vec![ConfigReplyPayload::Payload(b"not json".to_vec())]),
            // Unsupported reply schema.
            ConfigQueryResult::Replies(vec![ConfigReplyPayload::Payload(
                br#"{"schema":2,"outcome":"accepted","desired":null,"applied":null,"detail":"x"}"#
                    .to_vec(),
            )]),
            replies(payload_reply(
                "accepted",
                Some((1, 500)),
                None,
                "desired config accepted",
            )),
        ]);

        let attempts = [
            (t0, Duration::from_millis(500)),
            (t0 + Duration::from_millis(300), Duration::from_secs(1)),
            (t0 + Duration::from_secs(2), Duration::from_secs(2)),
            (t0 + Duration::from_secs(6), Duration::from_secs(4)),
            (t0 + Duration::from_secs(11), Duration::from_secs(5)),
        ];
        for (at, expected) in attempts {
            assert_eq!(
                queue.deliver_next(&transport, at).await.expect("deliver"),
                ConfigDelivery::Pending { retry_in: expected }
            );
            let rows = store.lock().await.config_requests().await.expect("rows");
            assert_eq!(rows[0].state, ConfigRequestState::Pending);
            assert_eq!(rows[0].detail, "");
            assert!(!uplink.is_online(at), "no valid reply yet");
        }

        assert_eq!(
            queue
                .deliver_next(&transport, t0 + Duration::from_secs(16))
                .await
                .expect("deliver"),
            ConfigDelivery::Resolved {
                outcome: ConfigOutcome::Accepted
            }
        );
        assert_eq!(transport.queries().len(), 6);
        assert!(uplink.is_online(t0 + Duration::from_secs(16)));
        let lines = lines.lock().unwrap().clone();
        let pending_lines: Vec<_> = lines
            .iter()
            .filter(|line| line.starts_with("Config request pending "))
            .collect();
        assert_eq!(pending_lines.len(), 4, "{lines:?}");

        // A matching reply reset the backoff: the next request starts at 500 ms.
        insert_request(&store, NODE, 1, 2, 250, 2_000).await;
        let transport = FakeConfigTransport::new(vec![ConfigQueryResult::Failed]);
        assert_eq!(
            queue
                .deliver_next(&transport, t0 + Duration::from_secs(20))
                .await
                .expect("deliver"),
            ConfigDelivery::Pending {
                retry_in: Duration::from_millis(500)
            }
        );
    }

    #[tokio::test]
    async fn pending_requests_submit_oldest_first_and_resolve_in_order() {
        let dir = temp_store();
        let store = shared(open_store(&dir).await);
        let first = insert_request(&store, NODE, 0, 1, 100, 1_000).await;
        let second = insert_request(&store, OTHER, 1, 2, 200, 2_000).await;
        let third = insert_request(&store, NODE, 0, 1, 300, 3_000).await;
        let (log, lines) = log_capture();
        let (mut queue, _uplink) = make_queue(&store, log);
        let t0 = Instant::now();
        let transport = FakeConfigTransport::new(vec![
            replies(payload_reply(
                "accepted",
                Some((1, 100)),
                None,
                "desired config accepted",
            )),
            replies(payload_reply(
                "conflict",
                Some((3, 400)),
                Some((3, 400)),
                "base revision 1 does not match current desired revision 3",
            )),
            replies(payload_reply(
                "invalid",
                None,
                None,
                "interval_ms must be greater than zero",
            )),
        ]);

        assert_eq!(
            queue.deliver_next(&transport, t0).await.expect("deliver"),
            ConfigDelivery::Resolved {
                outcome: ConfigOutcome::Accepted
            }
        );
        assert_eq!(
            queue.deliver_next(&transport, t0).await.expect("deliver"),
            ConfigDelivery::Resolved {
                outcome: ConfigOutcome::Conflict
            }
        );
        assert_eq!(
            queue.deliver_next(&transport, t0).await.expect("deliver"),
            ConfigDelivery::Resolved {
                outcome: ConfigOutcome::Invalid
            }
        );
        assert_eq!(
            queue.deliver_next(&transport, t0).await.expect("deliver"),
            ConfigDelivery::Idle
        );

        let queries = transport.queries();
        assert_eq!(queries.len(), 3);
        for (key, _) in &queries {
            assert_eq!(key, GATEWAY_CONFIG_KEY);
        }
        assert_eq!(queries[0].1, envelope_bytes(NODE, 0, 1, 100));
        assert_eq!(queries[1].1, envelope_bytes(OTHER, 1, 2, 200));
        assert_eq!(queries[2].1, envelope_bytes(NODE, 0, 1, 300));

        let rows = store.lock().await.config_requests().await.expect("rows");
        assert_eq!(
            rows.iter()
                .map(|row| (row.id, row.state))
                .collect::<Vec<_>>(),
            vec![
                (first.id, ConfigRequestState::Accepted),
                (second.id, ConfigRequestState::RejectedStale),
                (third.id, ConfigRequestState::Invalid),
            ]
        );
        let lines = lines.lock().unwrap().clone();
        assert!(lines.iter().any(|line| *line
            == format!("Config request node={NODE_HEX} base=0 revision=1 outcome=accepted")));
        assert!(lines.iter().any(|line| *line
            == format!("Config request node={OTHER_HEX} base=1 revision=2 outcome=conflict")));
        assert!(lines.iter().any(|line| *line
            == format!("Config request node={NODE_HEX} base=0 revision=1 outcome=invalid")));
    }

    #[tokio::test]
    async fn failed_oldest_request_blocks_newer_requests() {
        let dir = temp_store();
        let store = shared(open_store(&dir).await);
        insert_request(&store, NODE, 0, 1, 100, 1_000).await;
        insert_request(&store, OTHER, 0, 1, 200, 2_000).await;
        let (log, _lines) = log_capture();
        let (mut queue, _uplink) = make_queue(&store, log);
        let t0 = Instant::now();
        let transport = FakeConfigTransport::new(vec![
            ConfigQueryResult::Failed,
            replies(payload_reply(
                "accepted",
                Some((1, 100)),
                None,
                "desired config accepted",
            )),
            replies(payload_reply(
                "accepted",
                Some((1, 200)),
                None,
                "desired config accepted",
            )),
        ]);

        assert_eq!(
            queue.deliver_next(&transport, t0).await.expect("deliver"),
            ConfigDelivery::Pending {
                retry_in: Duration::from_millis(500)
            }
        );
        assert_eq!(transport.queries().len(), 1);
        assert_eq!(transport.queries()[0].1, envelope_bytes(NODE, 0, 1, 100));

        assert_eq!(
            queue
                .deliver_next(&transport, t0 + Duration::from_secs(1))
                .await
                .expect("deliver"),
            ConfigDelivery::Resolved {
                outcome: ConfigOutcome::Accepted
            }
        );
        assert_eq!(
            transport.queries()[1].1,
            envelope_bytes(NODE, 0, 1, 100),
            "the oldest request is retried before the newer one"
        );
        assert_eq!(
            queue
                .deliver_next(&transport, t0 + Duration::from_secs(1))
                .await
                .expect("deliver"),
            ConfigDelivery::Resolved {
                outcome: ConfigOutcome::Accepted
            }
        );
        assert_eq!(transport.queries()[2].1, envelope_bytes(OTHER, 0, 1, 200));
    }

    #[tokio::test]
    async fn pending_request_survives_reopen_and_resumes() {
        let dir = temp_store();
        let path = dir.path().join("mobile.db");
        let (log, lines) = log_capture();
        {
            let store = Store::open(&path, StoreCaps::default(), log.clone())
                .await
                .expect("store opens");
            let store = shared(store);
            let row = insert_request(&store, NODE, 2, 3, 250, 1_000).await;
            assert_eq!(row.state, ConfigRequestState::Pending);
        }

        let store = shared(
            Store::open(&path, StoreCaps::default(), log.clone())
                .await
                .expect("store reopens"),
        );
        let pending = store
            .lock()
            .await
            .pending_config_requests()
            .await
            .expect("pending");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].node_id, NODE);
        assert_eq!(pending[0].base_revision, 2);
        assert_eq!(pending[0].revision, 3);
        assert_eq!(pending[0].interval_ms, 250);

        let (mut queue, _uplink) = make_queue(&store, log);
        let t0 = Instant::now();
        let transport = FakeConfigTransport::new(vec![replies(payload_reply(
            "accepted",
            Some((3, 250)),
            None,
            "desired config accepted",
        ))]);
        assert_eq!(
            queue.deliver_next(&transport, t0).await.expect("deliver"),
            ConfigDelivery::Resolved {
                outcome: ConfigOutcome::Accepted
            }
        );
        let rows = store.lock().await.config_requests().await.expect("rows");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].state, ConfigRequestState::Accepted);
        assert!(
            store
                .lock()
                .await
                .pending_config_requests()
                .await
                .expect("pending")
                .is_empty()
        );
        let lines = lines.lock().unwrap().clone();
        assert!(
            lines.iter().any(|line| *line
                == format!("Config request node={NODE_HEX} base=2 revision=3 outcome=accepted")),
            "{lines:?}"
        );
    }

    #[tokio::test]
    async fn out_of_range_stored_values_mark_request_invalid_without_query() {
        let dir = temp_store();
        let store = shared(open_store(&dir).await);
        let big = i64::from(u32::MAX) + 1;
        let row = insert_request(&store, NODE, big, 1, 500, 1_000).await;
        let (log, lines) = log_capture();
        let (mut queue, _uplink) = make_queue(&store, log);
        let transport = FakeConfigTransport::new(vec![]);

        assert_eq!(
            queue
                .deliver_next(&transport, Instant::now())
                .await
                .expect("deliver"),
            ConfigDelivery::Resolved {
                outcome: ConfigOutcome::Invalid
            }
        );
        assert!(transport.queries().is_empty());
        let rows = store.lock().await.config_requests().await.expect("rows");
        assert_eq!(rows[0].id, row.id);
        assert_eq!(rows[0].state, ConfigRequestState::Invalid);
        assert!(
            rows[0].detail.contains("base_revision"),
            "{}",
            rows[0].detail
        );
        let lines = lines.lock().unwrap().clone();
        assert!(
            lines.iter().any(|line| *line
                == format!("Config request node={NODE_HEX} base={big} revision=1 outcome=invalid")),
            "{lines:?}"
        );
    }

    #[tokio::test]
    async fn queue_loop_resumes_stored_pending_and_wakes_on_new_requests() {
        let dir = temp_store();
        let store = shared(open_store(&dir).await);
        let first = insert_request(&store, NODE, 0, 1, 500, 1_000).await;
        let (log, lines) = log_capture();
        let transport = FakeConfigTransport::new(vec![
            replies(payload_reply(
                "accepted",
                Some((1, 500)),
                None,
                "desired config accepted",
            )),
            replies(payload_reply(
                "accepted",
                Some((2, 250)),
                None,
                "desired config accepted",
            )),
        ]);
        let wake = Arc::new(Notify::new());
        let handle = {
            let store = Arc::clone(&store);
            let transport = transport.clone();
            let wake = Arc::clone(&wake);
            let log = log.clone();
            tokio::spawn(async move {
                let uplink = Arc::new(UplinkStatus::new());
                let mut queue = ConfigQueue::with_shared(store, log, uplink);
                let _ = run_queue(&transport, &mut queue, &wake).await;
            })
        };

        // The stored pending request resumes on startup without any wake.
        wait_for_state(&store, first.id, ConfigRequestState::Accepted).await;

        // A new request queued through the HTTP API wakes the idle loop.
        let second = insert_request(&store, NODE, 1, 2, 250, 2_000).await;
        wake.notify_one();
        wait_for_state(&store, second.id, ConfigRequestState::Accepted).await;
        handle.abort();

        let lines = lines.lock().unwrap().clone();
        assert!(lines.iter().any(|line| *line
            == format!("Config request node={NODE_HEX} base=0 revision=1 outcome=accepted")));
        assert!(lines.iter().any(|line| *line
            == format!("Config request node={NODE_HEX} base=1 revision=2 outcome=accepted")));
        let state = store
            .lock()
            .await
            .config_state_for(&NODE)
            .await
            .expect("config state")
            .expect("row");
        assert_eq!(state.desired_revision, Some(2));
        assert_eq!(state.desired_interval_ms, Some(250));
    }
}
