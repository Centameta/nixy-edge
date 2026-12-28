//! Upload path for `mobile-gateway` (M3-5).
//!
//! The oldest pending row picks the node of a batch: up to `batch_max`
//! pending rows for that node are concatenated, in store order, into one
//! telemetry query published on `bench/gateway/telemetry`. The fleet server
//! replies with a version-2 `Ack` naming the records it committed; matching
//! rows are marked acked only after such an ack (`ack-after-commit`, partial
//! acks mark the listed rows only). Delivery failures back off exponentially
//! (500 ms, 1 s, 2 s, 4 s, 5 s) and an `Uplink unavailable` line is logged at
//! most once per second. [`UplinkStatus`] tracks online/offline freshness
//! from the last successful server reply.

use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use crate::SharedStore;
use crate::hex;
use crate::now_unix_ms;
use crate::store::{Logger, StoreError};
use wire_protocol::{AckRecords, Message, NodeId, RecordId, decode_v2};

/// Zenoh key the fleet server serves telemetry queryables on.
pub const GATEWAY_TELEMETRY_KEY: &str = "bench/gateway/telemetry";

/// How long to wait for a query reply before treating the uplink as failed.
pub const QUERY_TIMEOUT: Duration = Duration::from_secs(2);

/// First backoff after a failed delivery attempt.
pub const INITIAL_BACKOFF: Duration = Duration::from_millis(500);
/// Longest backoff between delivery attempts.
pub const MAX_BACKOFF: Duration = Duration::from_secs(5);
/// Minimum interval between `Uplink unavailable` log lines.
pub const UNAVAILABLE_LOG_INTERVAL: Duration = Duration::from_secs(1);

/// A successful server reply keeps the uplink online for this long.
pub const ONLINE_FRESHNESS: Duration = Duration::from_secs(5);

/// Exponential backoff between delivery attempts.
///
/// Advancing from [`INITIAL_BACKOFF`] produces 500 ms, 1 s, 2 s, 4 s, then
/// 5 s, and stays at 5 s afterwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Backoff {
    current: Duration,
}

impl Backoff {
    /// Starts a fresh backoff at [`INITIAL_BACKOFF`].
    pub fn new() -> Self {
        Self {
            current: INITIAL_BACKOFF,
        }
    }

    /// Returns the delay to wait before the next delivery attempt.
    pub fn current(&self) -> Duration {
        self.current
    }

    /// Resets the backoff to [`INITIAL_BACKOFF`] after a matching ack.
    pub fn reset(&mut self) {
        self.current = INITIAL_BACKOFF;
    }

    /// Doubles the backoff, capped at [`MAX_BACKOFF`], after a failure.
    pub fn advance(&mut self) {
        self.current = (self.current * 2).min(MAX_BACKOFF);
    }
}

impl Default for Backoff {
    fn default() -> Self {
        Self::new()
    }
}

/// Online/offline freshness state of the server uplink.
///
/// The uplink starts offline. It becomes online when the server replies with
/// a matching telemetry ack, and goes back offline once no successful reply
/// has been seen for [`ONLINE_FRESHNESS`].
#[derive(Debug, Default)]
pub struct UplinkStatus {
    last_reply: StdMutex<Option<Instant>>,
}

impl UplinkStatus {
    /// Creates an offline status with no reply seen yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records that the server replied successfully at `at`.
    pub fn mark_reply(&self, at: Instant) {
        *self
            .last_reply
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(at);
    }

    /// Returns `true` when a successful server reply arrived less than
    /// [`ONLINE_FRESHNESS`] before `now`.
    pub fn is_online(&self, now: Instant) -> bool {
        self.last_reply
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some_and(|last| now.saturating_duration_since(last) < ONLINE_FRESHNESS)
    }

    /// Returns `"online"` when [`is_online`](Self::is_online) holds for
    /// `now`, `"offline"` otherwise.
    pub fn label(&self, now: Instant) -> &'static str {
        if self.is_online(now) {
            "online"
        } else {
            "offline"
        }
    }
}

/// One reply payload from the fleet server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UplinkReply {
    /// A binary payload, expected to decode as a version-2 `Message::Ack`.
    Payload(Vec<u8>),
    /// The server returned an error reply.
    Error,
}

/// The outcome of one telemetry query to the fleet server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryResult {
    /// The query completed and yielded these replies (possibly none).
    Replies(Vec<UplinkReply>),
    /// The query could not be issued (transport error).
    Failed,
}

/// Transport used by the gateway state machine to send a stored frame or a
/// concatenated same-node batch of frames.
pub trait Uplink {
    /// Sends `payload` on the telemetry key and collects the replies.
    ///
    /// `received_at_ms` says when the gateway received each frame in the
    /// payload, in the same order.
    async fn query(&self, payload: &[u8], received_at_ms: &[i64]) -> QueryResult;
}

/// Production [`Uplink`]: publishes one telemetry query to the fleet server
/// and collects its replies within [`QUERY_TIMEOUT`].
pub struct ZenohUplink<'a> {
    session: &'a zenoh::Session,
}

impl<'a> ZenohUplink<'a> {
    /// Wraps a Zenoh session as a telemetry uplink.
    pub fn new(session: &'a zenoh::Session) -> Self {
        Self { session }
    }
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
            .get(GATEWAY_TELEMETRY_KEY)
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
                    collected.push(UplinkReply::Payload(sample.payload().to_bytes().to_vec()))
                }
                Err(_) => collected.push(UplinkReply::Error),
            }
        }
        QueryResult::Replies(collected)
    }
}

/// Decodes one version-2 `Message::Ack` reply and returns its record IDs when
/// it names `node_id`; anything else (invalid framing, a version-1 message, an
/// error reply) is not a matching ack. An empty record list matches too: the
/// server replied successfully but committed nothing.
pub fn matching_ack_records(payload: &[u8], node_id: &NodeId) -> Option<AckRecords> {
    match decode_v2(payload) {
        Ok(Message::Ack(ack)) if ack.node == *node_id => Some(ack.records),
        _ => None,
    }
}

/// Delivery state after one upload attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Delivery {
    /// Nothing pending to upload.
    Idle,
    /// At least one selected row was named by a matching ack and marked acked.
    Acked,
    /// No selected row was acknowledged; retry after `retry_in`.
    Unacked { retry_in: Duration },
}

/// Runtime state of the upload path: the durable store, the per-attempt
/// backoff, and the latest server-reply freshness used for `online`/`offline`
/// status.
pub struct Gateway {
    store: SharedStore,
    log: Logger,
    batch_max: usize,
    backoff: Backoff,
    last_unavailable_log: Option<Instant>,
    uplink_status: Arc<UplinkStatus>,
}

impl Gateway {
    /// Builds the upload state machine over a store shared with the HTTP API
    /// and config subscribers.
    pub fn with_shared(store: SharedStore, log: Logger, batch_max: usize) -> Self {
        Self {
            store,
            log,
            batch_max,
            backoff: Backoff::new(),
            last_unavailable_log: None,
            uplink_status: Arc::new(UplinkStatus::new()),
        }
    }

    /// Returns the shared handle to the durable store.
    pub fn store(&self) -> &SharedStore {
        &self.store
    }

    /// Returns the configured maximum batch size.
    pub fn batch_max(&self) -> usize {
        self.batch_max
    }

    /// Returns the shared uplink freshness state.
    ///
    /// The HTTP status endpoint added in M3-6 reads this state; M3-5 records
    /// successful replies into it.
    pub fn uplink_status(&self) -> &Arc<UplinkStatus> {
        &self.uplink_status
    }

    /// Takes the next same-node pending batch (up to `batch_max` rows),
    /// queries the uplink, and marks acked exactly the rows named by a
    /// matching version-2 `Ack` (`ack-after-commit`). Returns
    /// [`Delivery::Idle`] when the queue is empty.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when reading or updating the store fails.
    pub async fn deliver_next(
        &mut self,
        uplink: &impl Uplink,
        now: Instant,
    ) -> Result<Delivery, StoreError> {
        let rows = {
            let store = self.store.lock().await;
            store.next_pending_batch(self.batch_max).await?
        };
        let Some(oldest) = rows.first() else {
            return Ok(Delivery::Idle);
        };
        let node_id = oldest.node_id;
        let oldest_record_id = oldest.record_id;

        let mut query = Vec::new();
        for row in &rows {
            query.extend_from_slice(&row.payload);
        }
        if self.batch_max > 1 {
            (self.log)(&format!(
                "Batch query node={} records={}",
                hex(&node_id),
                rows.len()
            ));
        }
        let received_at_ms: Vec<i64> = rows.iter().map(|row| row.received_at_ms).collect();
        let result = uplink.query(&query, &received_at_ms).await;

        let mut acked_records: Vec<RecordId> = Vec::new();
        if let QueryResult::Replies(replies) = &result {
            for reply in replies {
                if let UplinkReply::Payload(payload) = reply
                    && let Some(records) = matching_ack_records(payload, &NodeId(node_id))
                {
                    self.uplink_status.mark_reply(now);
                    for record in records.as_slice() {
                        if !acked_records.contains(record) {
                            acked_records.push(*record);
                        }
                    }
                }
            }
        }

        let (deleted, pending) = {
            let mut store = self.store.lock().await;
            let mut deleted = 0usize;
            let mut pending = store.pending_count().await?;
            for row in &rows {
                if acked_records.contains(&RecordId(row.record_id))
                    && store
                        .ack(&row.node_id, &row.record_id, now_unix_ms())
                        .await?
                {
                    deleted += 1;
                    pending = store.pending_count().await?;
                    (self.log)(&format!(
                        "Acked node={} record={} pending={pending}",
                        hex(&row.node_id),
                        hex(&row.record_id)
                    ));
                }
            }
            (deleted, pending)
        };

        if deleted > 0 {
            if self.batch_max > 1 {
                (self.log)(&format!(
                    "Batch ack node={} records={deleted} pending={pending}",
                    hex(&node_id)
                ));
            }
            self.backoff.reset();
            self.last_unavailable_log = None;
            Ok(Delivery::Acked)
        } else {
            Ok(self.record_unack(NodeId(node_id), RecordId(oldest_record_id), now, pending))
        }
    }

    /// Records an unacknowledged attempt, logs a throttled `Uplink
    /// unavailable` line, advances the backoff, and returns the retry delay.
    fn record_unack(
        &mut self,
        node_id: NodeId,
        record_id: RecordId,
        now: Instant,
        pending: usize,
    ) -> Delivery {
        let retry_in = self.backoff.current();
        let should_log = self
            .last_unavailable_log
            .is_none_or(|last| now.saturating_duration_since(last) >= UNAVAILABLE_LOG_INTERVAL);
        if should_log {
            (self.log)(&format!(
                "Uplink unavailable for node={} record={}; retrying in {} ms (pending={pending})",
                hex(&node_id.0),
                hex(&record_id.0),
                retry_in.as_millis()
            ));
            self.last_unavailable_log = Some(now);
        }
        self.backoff.advance();
        Delivery::Unacked { retry_in }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{self, CommitOutcome, Store};
    use std::collections::VecDeque;
    use std::sync::Mutex as StdMutex;
    use tokio::sync::Mutex;
    use wire_protocol::{Ack, AckRecords, Message, Reading, encode};

    fn shared(store: Store) -> SharedStore {
        Arc::new(Mutex::new(store))
    }

    const NODE: NodeId = NodeId([1; 16]);
    const OTHER: NodeId = NodeId([2; 16]);

    fn record(byte: u8) -> RecordId {
        RecordId([byte; 16])
    }

    fn telemetry_frame(node: NodeId, record: RecordId, temperature_centi_c: i16) -> Vec<u8> {
        let mut buffer = [0u8; 64];
        let encoded = encode(
            &Message::Telemetry(Reading {
                node,
                record,
                temperature_centi_c,
            }),
            &mut buffer,
        )
        .expect("telemetry frame fits");
        encoded.to_vec()
    }

    fn ack_reply(node: NodeId, records: &[RecordId]) -> Vec<u8> {
        let mut ack_records = AckRecords::new();
        for record in records {
            ack_records.push(*record).expect("ack list fits");
        }
        let mut buffer = [0u8; 256];
        let encoded = encode(
            &Message::Ack(Ack {
                node,
                records: ack_records,
            }),
            &mut buffer,
        )
        .expect("ack fits");
        encoded.to_vec()
    }

    type RecordedQuery = (String, Vec<u8>, Vec<u8>);

    struct FakeUplink {
        results: StdMutex<VecDeque<QueryResult>>,
        queries: StdMutex<Vec<RecordedQuery>>,
    }

    impl FakeUplink {
        fn new(results: Vec<QueryResult>) -> Self {
            Self {
                results: StdMutex::new(VecDeque::from(results)),
                queries: StdMutex::new(Vec::new()),
            }
        }

        fn queries(&self) -> Vec<RecordedQuery> {
            self.queries.lock().unwrap().clone()
        }
    }

    impl Uplink for FakeUplink {
        async fn query(&self, payload: &[u8], received_at_ms: &[i64]) -> QueryResult {
            let attachment: Vec<u8> = received_at_ms
                .iter()
                .flat_map(|time| time.to_be_bytes())
                .collect();
            self.queries.lock().unwrap().push((
                GATEWAY_TELEMETRY_KEY.to_string(),
                payload.to_vec(),
                attachment,
            ));
            self.results
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(QueryResult::Failed)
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

    async fn commit_for(
        store: &mut Store,
        node: NodeId,
        record: RecordId,
        temperature_centi_c: i16,
    ) -> CommitOutcome {
        let frame = telemetry_frame(node, record, temperature_centi_c);
        store
            .commit(
                &node.0,
                &record.0,
                &frame,
                temperature_centi_c,
                now_unix_ms(),
                now_unix_ms(),
            )
            .await
            .expect("commit")
    }

    async fn commit(store: &mut Store, record: RecordId, temperature_centi_c: i16) {
        commit_for(store, NODE, record, temperature_centi_c).await;
    }

    async fn pending_count(store: &SharedStore) -> usize {
        store
            .lock()
            .await
            .pending_count()
            .await
            .expect("pending count")
    }

    #[test]
    fn default_backoff_sequence() {
        let mut backoff = Backoff::new();
        assert_eq!(backoff.current(), INITIAL_BACKOFF);
        backoff.advance();
        assert_eq!(backoff.current(), Duration::from_secs(1));
        backoff.advance();
        assert_eq!(backoff.current(), Duration::from_secs(2));
        backoff.advance();
        assert_eq!(backoff.current(), Duration::from_secs(4));
        backoff.advance();
        assert_eq!(backoff.current(), MAX_BACKOFF);
        backoff.advance();
        assert_eq!(backoff.current(), MAX_BACKOFF);
        backoff.reset();
        assert_eq!(backoff.current(), INITIAL_BACKOFF);
    }

    #[test]
    fn uplink_status_starts_offline_and_becomes_online_after_reply() {
        let status = UplinkStatus::new();
        let t0 = Instant::now();
        assert!(!status.is_online(t0));
        assert_eq!(status.label(t0), "offline");
        status.mark_reply(t0);
        assert!(status.is_online(t0 + Duration::from_secs(1)));
        assert_eq!(status.label(t0 + Duration::from_secs(1)), "online");
        assert!(!status.is_online(t0 + ONLINE_FRESHNESS));
        assert_eq!(status.label(t0 + ONLINE_FRESHNESS), "offline");
    }

    #[tokio::test]
    async fn deliver_next_is_idle_with_empty_queue() {
        let dir = temp_store();
        let (log, _lines) = log_capture();
        let store = store::Store::open(
            dir.path().join("mobile.db"),
            store::StoreCaps::default(),
            log.clone(),
        )
        .await
        .expect("store opens");
        let mut gateway = Gateway::with_shared(shared(store), log, 4);
        let uplink = FakeUplink::new(vec![]);
        assert_eq!(
            gateway
                .deliver_next(&uplink, Instant::now())
                .await
                .expect("deliver"),
            Delivery::Idle
        );
        assert!(uplink.queries().is_empty());
    }

    #[tokio::test]
    async fn batch_selection_is_oldest_first_same_node() {
        let dir = temp_store();
        let (log, _lines) = log_capture();
        let mut store = store::Store::open(
            dir.path().join("mobile.db"),
            store::StoreCaps::default(),
            log.clone(),
        )
        .await
        .expect("store opens");
        // Interleave two nodes. The oldest pending row (NODE 0xb) picks the
        // batch node, so the capacity-2 batch is NODE 0xb then NODE 0xa1,
        // skipping the older-inserted OTHER row between them.
        commit(&mut store, record(0xb), 20).await;
        commit_for(&mut store, OTHER, record(0xc), 30).await;
        commit(&mut store, record(0xa1), 21).await;
        commit_for(&mut store, OTHER, record(0xd), 31).await;
        commit(&mut store, record(0xa2), 22).await;

        let t0 = Instant::now();
        let mut gateway = Gateway::with_shared(shared(store), log, 2);
        let uplink = FakeUplink::new(vec![
            QueryResult::Replies(vec![UplinkReply::Payload(ack_reply(
                NODE,
                &[record(0xb), record(0xa1)],
            ))]),
            QueryResult::Replies(vec![UplinkReply::Payload(ack_reply(
                OTHER,
                &[record(0xc), record(0xd)],
            ))]),
            QueryResult::Replies(vec![UplinkReply::Payload(ack_reply(NODE, &[record(0xa2)]))]),
        ]);

        assert_eq!(
            gateway.deliver_next(&uplink, t0).await.expect("deliver"),
            Delivery::Acked
        );
        assert_eq!(pending_count(gateway.store()).await, 3);
        let queries = uplink.queries();
        assert_eq!(queries.len(), 1);
        assert_eq!(queries[0].0, GATEWAY_TELEMETRY_KEY);
        assert_eq!(
            queries[0].1,
            [
                telemetry_frame(NODE, record(0xb), 20),
                telemetry_frame(NODE, record(0xa1), 21)
            ]
            .concat()
        );
        assert_eq!(queries[0].2.len(), 2 * 8);

        // The next batch is the other node's oldest rows, not NODE 0xa2.
        assert_eq!(
            gateway
                .deliver_next(&uplink, t0 + Duration::from_secs(1))
                .await
                .expect("deliver"),
            Delivery::Acked
        );
        assert_eq!(pending_count(gateway.store()).await, 1);
        let queries = uplink.queries();
        assert_eq!(queries.len(), 2);
        assert_eq!(
            queries[1].1,
            [
                telemetry_frame(OTHER, record(0xc), 30),
                telemetry_frame(OTHER, record(0xd), 31)
            ]
            .concat()
        );

        assert_eq!(
            gateway
                .deliver_next(&uplink, t0 + Duration::from_secs(2))
                .await
                .expect("deliver"),
            Delivery::Acked
        );
        assert_eq!(pending_count(gateway.store()).await, 0);
        assert_eq!(
            gateway
                .deliver_next(&uplink, t0 + Duration::from_secs(3))
                .await
                .expect("deliver"),
            Delivery::Idle
        );
    }

    #[tokio::test]
    async fn matching_ack_marks_listed_rows_only() {
        let dir = temp_store();
        let (log, _lines) = log_capture();
        let mut store = store::Store::open(
            dir.path().join("mobile.db"),
            store::StoreCaps::default(),
            log.clone(),
        )
        .await
        .expect("store opens");
        commit(&mut store, record(0xa1), 21).await;
        commit(&mut store, record(0xa2), 22).await;
        commit(&mut store, record(0xa3), 23).await;

        let t0 = Instant::now();
        let mut gateway = Gateway::with_shared(shared(store), log, 3);
        let uplink = FakeUplink::new(vec![QueryResult::Replies(vec![UplinkReply::Payload(
            ack_reply(NODE, &[record(0xa1), record(0xa3)]),
        )])]);
        assert_eq!(
            gateway.deliver_next(&uplink, t0).await.expect("deliver"),
            Delivery::Acked
        );
        assert_eq!(pending_count(gateway.store()).await, 1);
        let lines = _lines.lock().unwrap().clone();
        assert!(lines.iter().any(|line| line
            == "Acked node=01010101010101010101010101010101 record=a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1 pending=2"));
        assert!(lines.iter().any(|line| line
            == "Acked node=01010101010101010101010101010101 record=a3a3a3a3a3a3a3a3a3a3a3a3a3a3a3a3 pending=1"));
        assert!(lines.iter().any(|line| {
            line.contains("Batch ack node=01010101010101010101010101010101 records=2 pending=1")
        }));
        // The unacknowledged middle row stays pending; the next attempt goes
        // straight to the query (acked delivery resets the backoff).
        let uplink = FakeUplink::new(vec![QueryResult::Replies(vec![UplinkReply::Payload(
            ack_reply(NODE, &[record(0xa2)]),
        )])]);
        assert_eq!(
            gateway
                .deliver_next(&uplink, t0 + Duration::from_secs(1))
                .await
                .expect("deliver"),
            Delivery::Acked
        );
        assert_eq!(pending_count(gateway.store()).await, 0);
    }

    #[tokio::test]
    async fn wrong_node_ack_is_ignored() {
        let dir = temp_store();
        let (log, _lines) = log_capture();
        let mut store = store::Store::open(
            dir.path().join("mobile.db"),
            store::StoreCaps::default(),
            log.clone(),
        )
        .await
        .expect("store opens");
        commit(&mut store, record(0xa1), 21).await;

        let t0 = Instant::now();
        let mut gateway = Gateway::with_shared(shared(store), log, 4);
        let uplink = FakeUplink::new(vec![QueryResult::Replies(vec![UplinkReply::Payload(
            ack_reply(OTHER, &[record(0xa1)]),
        )])]);
        assert_eq!(
            gateway.deliver_next(&uplink, t0).await.expect("deliver"),
            Delivery::Unacked {
                retry_in: INITIAL_BACKOFF
            }
        );
        assert_eq!(pending_count(gateway.store()).await, 1);
        assert_eq!(gateway.uplink_status().label(t0), "offline");
        assert!(
            _lines
                .lock()
                .unwrap()
                .iter()
                .any(|line| line.contains("Uplink unavailable"))
        );
    }

    #[tokio::test]
    async fn missing_error_and_unknown_record_replies_leave_row_pending() {
        let dir = temp_store();
        let (log, _lines) = log_capture();
        let mut store = store::Store::open(
            dir.path().join("mobile.db"),
            store::StoreCaps::default(),
            log.clone(),
        )
        .await
        .expect("store opens");
        commit(&mut store, record(0xa1), 21).await;

        let t0 = Instant::now();
        let mut gateway = Gateway::with_shared(shared(store), log, 4);
        let uplink = FakeUplink::new(vec![
            // No reply at all.
            QueryResult::Replies(vec![]),
            // Explicit server error reply.
            QueryResult::Replies(vec![UplinkReply::Error]),
            // Query could not be issued.
            QueryResult::Failed,
            // Matching node, but the ack names a record we did not send.
            QueryResult::Replies(vec![UplinkReply::Payload(ack_reply(NODE, &[record(0xff)]))]),
        ]);
        let attempts = [
            (t0, INITIAL_BACKOFF),
            (t0 + Duration::from_millis(300), Duration::from_secs(1)),
            (t0 + Duration::from_secs(2), Duration::from_secs(2)),
            (t0 + Duration::from_secs(6), Duration::from_secs(4)),
        ];
        for (at, expected) in attempts {
            let delivery = gateway.deliver_next(&uplink, at).await.expect("deliver");
            assert_eq!(delivery, Delivery::Unacked { retry_in: expected });
            assert_eq!(pending_count(gateway.store()).await, 1);
        }
        let lines = _lines.lock().unwrap().clone();
        let unavailable: Vec<_> = lines
            .iter()
            .filter(|line| line.contains("Uplink unavailable"))
            .collect();
        // t0 logs, t0+300 ms is throttled, t0+2 s and t0+6 s log again.
        assert_eq!(unavailable.len(), 3);
        assert!(unavailable[0].contains("retrying in 500 ms"));
        assert!(unavailable[1].contains("retrying in 2000 ms"));
        assert!(unavailable[2].contains("retrying in 4000 ms"));
    }

    #[tokio::test]
    async fn failures_back_off_to_five_seconds_and_throttle_logs() {
        let dir = temp_store();
        let (log, _lines) = log_capture();
        let mut store = store::Store::open(
            dir.path().join("mobile.db"),
            store::StoreCaps::default(),
            log.clone(),
        )
        .await
        .expect("store opens");
        commit(&mut store, record(0xa1), 21).await;

        let t0 = Instant::now();
        let mut gateway = Gateway::with_shared(shared(store), log, 4);
        let uplink = FakeUplink::new(vec![QueryResult::Failed; 6]);
        let attempts = [
            (t0, Duration::from_millis(500)),
            (t0 + Duration::from_millis(300), Duration::from_secs(1)),
            (t0 + Duration::from_secs(2), Duration::from_secs(2)),
            (t0 + Duration::from_secs(6), Duration::from_secs(4)),
            (t0 + Duration::from_secs(11), MAX_BACKOFF),
            (t0 + Duration::from_secs(16), MAX_BACKOFF),
        ];
        for (at, expected) in attempts {
            let delivery = gateway.deliver_next(&uplink, at).await.expect("deliver");
            assert_eq!(delivery, Delivery::Unacked { retry_in: expected });
        }
        let lines = _lines.lock().unwrap().clone();
        let unavailable: Vec<_> = lines
            .iter()
            .filter(|line| line.contains("Uplink unavailable"))
            .collect();
        // Attempts at t0, t0+2 s, t0+6 s, t0+11 s, and t0+16 s log; the
        // t0+300 ms attempt is inside the one-second throttle window.
        assert_eq!(unavailable.len(), 5);
        assert!(unavailable[0].contains("retrying in 500 ms"));
        assert!(unavailable[1].contains("retrying in 2000 ms"));
        assert!(unavailable[2].contains("retrying in 4000 ms"));
        assert!(unavailable[3].contains("retrying in 5000 ms"));
        assert!(unavailable[4].contains("retrying in 5000 ms"));
    }

    #[tokio::test]
    async fn matching_ack_resets_backoff_and_marks_uplink_online() {
        let dir = temp_store();
        let (log, _lines) = log_capture();
        let mut store = store::Store::open(
            dir.path().join("mobile.db"),
            store::StoreCaps::default(),
            log.clone(),
        )
        .await
        .expect("store opens");
        commit(&mut store, record(0xa1), 21).await;
        commit(&mut store, record(0xa2), 22).await;

        let t0 = Instant::now();
        let mut gateway = Gateway::with_shared(shared(store), log, 4);
        assert_eq!(gateway.uplink_status().label(t0), "offline");
        // First failure: the oldest row (0xa1) is unacked, backoff starts at 500 ms.
        let uplink = FakeUplink::new(vec![QueryResult::Failed]);
        assert_eq!(
            gateway.deliver_next(&uplink, t0).await.expect("deliver"),
            Delivery::Unacked {
                retry_in: INITIAL_BACKOFF
            }
        );
        // A matched ack for 0xa1 marks it acked; 0xa2 stays pending; backoff resets.
        let t1 = t0 + Duration::from_secs(1);
        let uplink = FakeUplink::new(vec![QueryResult::Replies(vec![UplinkReply::Payload(
            ack_reply(NODE, &[record(0xa1)]),
        )])]);
        assert_eq!(
            gateway.deliver_next(&uplink, t1).await.expect("deliver"),
            Delivery::Acked
        );
        assert_eq!(pending_count(gateway.store()).await, 1);
        assert_eq!(gateway.uplink_status().label(t1), "online");
        assert!(
            gateway
                .uplink_status()
                .is_online(t1 + Duration::from_secs(4))
        );
        assert!(!gateway.uplink_status().is_online(t1 + ONLINE_FRESHNESS));
        assert_eq!(
            gateway.uplink_status().label(t1 + ONLINE_FRESHNESS),
            "offline"
        );
        // The next failure retries at 500 ms again instead of advancing to 1 s.
        let uplink = FakeUplink::new(vec![QueryResult::Failed]);
        assert_eq!(
            gateway
                .deliver_next(&uplink, t1 + Duration::from_secs(1))
                .await
                .expect("deliver"),
            Delivery::Unacked {
                retry_in: INITIAL_BACKOFF
            }
        );
    }

    #[test]
    fn matching_ack_records_decodes_v2_and_rejects_everything_else() {
        let payload = ack_reply(NODE, &[record(0xa1)]);
        assert_eq!(
            matching_ack_records(&payload, &NODE).unwrap().as_slice(),
            &[record(0xa1)]
        );
        // Wrong node: not a matching ack.
        assert!(matching_ack_records(&payload, &OTHER).is_none());
        // Version-1 frames are rejected by the v2 decoder.
        let telemetry = telemetry_frame(NODE, record(0xa1), 21);
        assert!(matching_ack_records(&telemetry, &NODE).is_none());
        // Garbage is rejected.
        assert!(matching_ack_records(b"not a message", &NODE).is_none());
    }
}
