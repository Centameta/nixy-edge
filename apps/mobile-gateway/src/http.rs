//! Loopback HTTP API and PWA static serving for `mobile-gateway` (M3-6).
//!
//! Every `/api/*` response carries `Cache-Control: no-store`. `GET /api/status`
//! reports queue counts, nodes, timestamps, caps, and uplink freshness;
//! `GET /api/readings` returns the last 128 stored readings with an
//! `x-local-status` freshness header; `GET /api/config` merges record nodes,
//! cached desired/applied config, and queued requests; `POST /api/config/request`
//! validates and queues a pending request. Everything else is served from
//! `--ui-dir` through [`ServeDir`].

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    extract::{State, rejection::JsonRejection},
    http::{StatusCode, header::CACHE_CONTROL},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tower_http::services::ServeDir;

use crate::store::{ConfigRequestRow, StoreCaps, StoreError};
use crate::uplink::UplinkStatus;
use crate::{SharedStore, hex, now_unix_ms};

/// Schema version of every JSON API response.
pub(crate) const API_SCHEMA: u32 = 1;
/// Maximum number of readings returned by `GET /api/readings`.
pub(crate) const READINGS_LIMIT: usize = 128;
/// Freshness window for `x-local-status` (`waiting` -> `live` -> `stale`).
pub(crate) const LOCAL_STALE_AFTER: Duration = Duration::from_secs(5);
/// Cache-Control value applied to every API response.
const NO_STORE: &str = "no-store";

/// Freshness of the last new local telemetry commit.
///
/// `GET /api/readings` reports `waiting` before the first commit, `live` while
/// the last new commit is under [`LOCAL_STALE_AFTER`] old, and `stale`
/// afterwards (the same rule as the fleet API's telemetry status).
#[derive(Debug, Default)]
pub(crate) struct LocalStatus {
    last_commit: StdMutex<Option<Instant>>,
}

impl LocalStatus {
    /// Creates a status with no commit seen yet (`waiting`).
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a new local commit at `at`.
    pub fn note_commit(&self, at: Instant) {
        *self
            .last_commit
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(at);
    }

    /// Returns `waiting`, `live`, or `stale` for `now`.
    pub fn label(&self, now: Instant) -> &'static str {
        match *self
            .last_commit
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            None => "waiting",
            Some(at) if now.saturating_duration_since(at) >= LOCAL_STALE_AFTER => "stale",
            Some(_) => "live",
        }
    }
}

/// Shared state for the loopback HTTP API.
#[derive(Clone)]
pub(crate) struct ApiState {
    /// Durable local store shared with the Zenoh ingest and upload tasks.
    store: SharedStore,
    /// Uplink freshness updated by successful telemetry acks.
    uplink: Arc<UplinkStatus>,
    /// Last new local commit freshness for `x-local-status`.
    local: Arc<LocalStatus>,
    /// Store capacity caps reported by `GET /api/status`.
    caps: StoreCaps,
    /// Wake signal for the config request queue after a request is queued.
    config_wake: Arc<Notify>,
}

impl ApiState {
    /// Builds API state over the shared store and freshness trackers.
    pub fn new(
        store: SharedStore,
        uplink: Arc<UplinkStatus>,
        local: Arc<LocalStatus>,
        caps: StoreCaps,
    ) -> Self {
        Self {
            store,
            uplink,
            local,
            caps,
            config_wake: Arc::new(Notify::new()),
        }
    }

    /// Returns the wake signal the config request queue awaits when idle.
    pub fn config_wake(&self) -> Arc<Notify> {
        Arc::clone(&self.config_wake)
    }
}

/// `caps` object in `GET /api/status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct StatusCaps {
    store_max_rows: usize,
    store_max_bytes: usize,
    history_max_rows: usize,
    history_max_bytes: usize,
}

impl From<StoreCaps> for StatusCaps {
    fn from(caps: StoreCaps) -> Self {
        Self {
            store_max_rows: caps.max_pending_rows,
            store_max_bytes: caps.max_pending_bytes,
            history_max_rows: caps.max_history_rows,
            history_max_bytes: caps.max_history_bytes,
        }
    }
}

/// `GET /api/status` response (schema 1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StatusResponse {
    schema: u32,
    uplink: String,
    pending: usize,
    uploaded: usize,
    history: usize,
    nodes: Vec<String>,
    last_ack_at_ms: Option<i64>,
    last_received_at_ms: Option<i64>,
    caps: StatusCaps,
}

/// Desired or applied revision/interval snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct ConfigSnapshot {
    revision: i64,
    interval_ms: i64,
}

/// One config request as shown under `GET /api/config`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RequestView {
    revision: i64,
    base_revision: i64,
    interval_ms: i64,
    state: String,
    detail: String,
    created_at_ms: i64,
    updated_at_ms: i64,
}

impl From<&ConfigRequestRow> for RequestView {
    fn from(row: &ConfigRequestRow) -> Self {
        Self {
            revision: row.revision,
            base_revision: row.base_revision,
            interval_ms: row.interval_ms,
            state: row.state.as_str().to_string(),
            detail: row.detail.clone(),
            created_at_ms: row.created_at_ms,
            updated_at_ms: row.updated_at_ms,
        }
    }
}

/// `POST /api/config/request` 202 body: the inserted request row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RequestRowView {
    id: i64,
    node: [u8; 16],
    base_revision: i64,
    revision: i64,
    interval_ms: i64,
    state: String,
    detail: String,
    created_at_ms: i64,
    updated_at_ms: i64,
}

impl From<ConfigRequestRow> for RequestRowView {
    fn from(row: ConfigRequestRow) -> Self {
        Self {
            id: row.id,
            node: row.node_id,
            base_revision: row.base_revision,
            revision: row.revision,
            interval_ms: row.interval_ms,
            state: row.state.as_str().to_string(),
            detail: row.detail,
            created_at_ms: row.created_at_ms,
            updated_at_ms: row.updated_at_ms,
        }
    }
}

/// One node entry in `GET /api/config`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct NodeConfigView {
    node: [u8; 16],
    desired: Option<ConfigSnapshot>,
    applied: Option<ConfigSnapshot>,
    requests: Vec<RequestView>,
}

impl NodeConfigView {
    fn empty(node: [u8; 16]) -> Self {
        Self {
            node,
            desired: None,
            applied: None,
            requests: Vec::new(),
        }
    }
}

/// `GET /api/config` response (schema 1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ConfigResponse {
    schema: u32,
    nodes: Vec<NodeConfigView>,
}

/// Body of `POST /api/config/request`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct ConfigRequestPayload {
    node: Vec<u8>,
    interval_ms: u32,
    #[serde(default)]
    revision: Option<u32>,
    #[serde(default)]
    base_revision: Option<u32>,
}

/// Builds the API router with [`ServeDir`] fallback for `ui_dir`.
pub(crate) fn router(state: ApiState, ui_dir: impl AsRef<Path>) -> Router {
    Router::new()
        .route("/api/status", get(status))
        .route("/api/readings", get(readings))
        .route("/api/config", get(config))
        .route("/api/config/request", post(request_config))
        .with_state(state)
        .fallback_service(ServeDir::new(ui_dir))
}

/// Rejects any HTTP bind address that is not loopback.
pub(crate) fn ensure_loopback(addr: std::net::SocketAddr) -> Result<(), String> {
    if addr.ip().is_loopback() {
        Ok(())
    } else {
        Err(format!(
            "the mobile gateway HTTP API must bind to a loopback address, got {addr}"
        ))
    }
}

/// Verifies `ui_dir/index.html` exists, naming the missing path otherwise.
pub(crate) fn resolve_ui_dir(ui_dir: &Path) -> Result<PathBuf, String> {
    let index = ui_dir.join("index.html");
    if !index.is_file() {
        return Err(format!(
            "mobile UI index.html not found at {} (set --ui-dir or NIXY_MOBILE_UI_DIR to the built PWA directory)",
            index.display()
        ));
    }
    Ok(ui_dir.to_path_buf())
}

async fn status(State(state): State<ApiState>) -> Response {
    let (stats, nodes) = {
        let store = state.store.lock().await;
        let stats = match store.record_stats().await {
            Ok(stats) => stats,
            Err(error) => return store_failure(error),
        };
        let nodes = match store.record_nodes().await {
            Ok(nodes) => nodes,
            Err(error) => return store_failure(error),
        };
        (stats, nodes)
    };
    let body = StatusResponse {
        schema: API_SCHEMA,
        uplink: state.uplink.label(Instant::now()).to_string(),
        pending: stats.pending,
        uploaded: stats.uploaded,
        history: stats.history,
        nodes: nodes.iter().map(hex).collect(),
        last_ack_at_ms: stats.last_ack_at_ms,
        last_received_at_ms: stats.last_received_at_ms,
        caps: StatusCaps::from(state.caps),
    };
    ([(CACHE_CONTROL.as_str(), NO_STORE)], Json(body)).into_response()
}

async fn readings(State(state): State<ApiState>) -> Response {
    let readings = {
        let store = state.store.lock().await;
        match store.recent_readings(READINGS_LIMIT).await {
            Ok(readings) => readings,
            Err(error) => return store_failure(error),
        }
    };
    (
        [
            (CACHE_CONTROL.as_str(), NO_STORE),
            ("x-local-status", state.local.label(Instant::now())),
        ],
        Json(readings),
    )
        .into_response()
}

async fn config(State(state): State<ApiState>) -> Response {
    let (record_nodes, config_state, requests) = {
        let store = state.store.lock().await;
        let record_nodes = match store.record_nodes().await {
            Ok(nodes) => nodes,
            Err(error) => return store_failure(error),
        };
        let config_state = match store.config_state().await {
            Ok(rows) => rows,
            Err(error) => return store_failure(error),
        };
        let requests = match store.config_requests().await {
            Ok(rows) => rows,
            Err(error) => return store_failure(error),
        };
        (record_nodes, config_state, requests)
    };

    let mut nodes: BTreeMap<[u8; 16], NodeConfigView> = BTreeMap::new();
    for node in record_nodes {
        nodes
            .entry(node)
            .or_insert_with(|| NodeConfigView::empty(node));
    }
    for row in config_state {
        let entry = nodes
            .entry(row.node_id)
            .or_insert_with(|| NodeConfigView::empty(row.node_id));
        entry.desired = snapshot(row.desired_revision, row.desired_interval_ms);
        entry.applied = snapshot(row.applied_revision, row.applied_interval_ms);
    }
    for row in requests {
        let entry = nodes
            .entry(row.node_id)
            .or_insert_with(|| NodeConfigView::empty(row.node_id));
        entry.requests.push(RequestView::from(&row));
    }

    let body = ConfigResponse {
        schema: API_SCHEMA,
        nodes: nodes.into_values().collect(),
    };
    ([(CACHE_CONTROL.as_str(), NO_STORE)], Json(body)).into_response()
}

async fn request_config(
    State(state): State<ApiState>,
    payload: Result<Json<ConfigRequestPayload>, JsonRejection>,
) -> Response {
    let Json(request) = match payload {
        Ok(payload) => payload,
        Err(rejection) => return bad_request(rejection.body_text()),
    };
    let node: [u8; 16] = match <[u8; 16]>::try_from(request.node.as_slice()) {
        Ok(node) => node,
        Err(_) => {
            return bad_request(format!("node must be 16 bytes, got {}", request.node.len()));
        }
    };
    if request.interval_ms == 0 {
        return bad_request("interval_ms must be greater than zero".to_string());
    }
    if request.revision == Some(0) {
        return bad_request("revision must be greater than zero".to_string());
    }

    let cached = {
        let store = state.store.lock().await;
        match store.config_state_for(&node).await {
            Ok(row) => row,
            Err(error) => return store_failure(error),
        }
    };
    let cached_desired = cached.as_ref().and_then(|row| row.desired_revision);
    let cached_applied = cached.as_ref().and_then(|row| row.applied_revision);
    let base_revision = match request.base_revision {
        Some(base) => base,
        None => match cached_revision(cached_desired, "desired") {
            Ok(Some(value)) => value,
            Ok(None) => 0,
            Err(message) => return bad_request(message),
        },
    };
    let revision = match request.revision {
        Some(revision) => revision,
        None => {
            let applied = match cached_revision(cached_applied, "applied") {
                Ok(value) => value.unwrap_or(0),
                Err(message) => return bad_request(message),
            };
            let highest = base_revision.max(applied);
            match highest.checked_add(1) {
                Some(revision) => revision,
                None => {
                    return bad_request(format!(
                        "revision overflows u32: base_revision {base_revision} and cached applied revision {applied}"
                    ));
                }
            }
        }
    };

    let now = now_unix_ms();
    let row = {
        let mut store = state.store.lock().await;
        match store
            .insert_config_request(
                &node,
                i64::from(base_revision),
                i64::from(revision),
                i64::from(request.interval_ms),
                now,
            )
            .await
        {
            Ok(row) => row,
            Err(error) => return store_failure(error),
        }
    };
    state.config_wake.notify_one();
    (
        StatusCode::ACCEPTED,
        [(CACHE_CONTROL.as_str(), NO_STORE)],
        Json(RequestRowView::from(row)),
    )
        .into_response()
}

fn snapshot(revision: Option<i64>, interval_ms: Option<i64>) -> Option<ConfigSnapshot> {
    match (revision, interval_ms) {
        (Some(revision), Some(interval_ms)) => Some(ConfigSnapshot {
            revision,
            interval_ms,
        }),
        _ => None,
    }
}

fn cached_revision(value: Option<i64>, kind: &str) -> Result<Option<u32>, String> {
    match value {
        None => Ok(None),
        Some(value) => u32::try_from(value)
            .map(Some)
            .map_err(|_| format!("cached {kind} revision {value} is out of range")),
    }
}

fn store_failure(error: StoreError) -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        [(CACHE_CONTROL.as_str(), NO_STORE)],
        format!("store error: {error}"),
    )
        .into_response()
}

fn bad_request(message: String) -> Response {
    (
        StatusCode::BAD_REQUEST,
        [(CACHE_CONTROL.as_str(), NO_STORE)],
        message,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{ConfigRequestState, Logger, Store};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use wire_protocol::{Message, NodeId, Reading, RecordId, encode};

    const NODE: [u8; 16] = [1; 16];
    const OTHER: [u8; 16] = [2; 16];
    const NODE_HEX: &str = "01010101010101010101010101010101";
    const OTHER_HEX: &str = "02020202020202020202020202020202";

    fn record(byte: u8) -> RecordId {
        RecordId([byte; 16])
    }

    fn record_index(index: u32) -> RecordId {
        let mut bytes = [0u8; 16];
        bytes[12..].copy_from_slice(&index.to_be_bytes());
        RecordId(bytes)
    }

    fn silent_logger() -> Logger {
        Arc::new(|_| {})
    }

    async fn open_store(dir: &tempfile::TempDir, caps: StoreCaps) -> Store {
        Store::open(dir.path().join("mobile.db"), caps, silent_logger())
            .await
            .expect("store opens")
    }

    fn telemetry_frame(node: [u8; 16], record: RecordId, temperature_centi_c: i16) -> Vec<u8> {
        let mut buffer = [0u8; 64];
        encode(
            &Message::Telemetry(Reading {
                node: NodeId(node),
                record,
                temperature_centi_c,
            }),
            &mut buffer,
        )
        .expect("telemetry fits")
        .to_vec()
    }

    async fn commit(
        store: &mut Store,
        node: [u8; 16],
        record: RecordId,
        temperature_centi_c: i16,
        received_at_ms: i64,
        committed_at_ms: i64,
    ) {
        let frame = telemetry_frame(node, record, temperature_centi_c);
        store
            .commit(
                &node,
                &record.0,
                &frame,
                temperature_centi_c,
                received_at_ms,
                committed_at_ms,
            )
            .await
            .expect("commit");
    }

    fn api_state(store: Store, caps: StoreCaps) -> ApiState {
        ApiState::new(
            Arc::new(tokio::sync::Mutex::new(store)),
            Arc::new(UplinkStatus::new()),
            Arc::new(LocalStatus::new()),
            caps,
        )
    }

    async fn response_parts(response: Response) -> (StatusCode, Option<String>, String) {
        let status = response.status();
        let cache_control = response
            .headers()
            .get(CACHE_CONTROL)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            cache_control,
            String::from_utf8(body.to_vec()).expect("utf8 body"),
        )
    }

    fn request_payload(
        node: [u8; 16],
        interval_ms: u32,
        revision: Option<u32>,
        base_revision: Option<u32>,
    ) -> ConfigRequestPayload {
        ConfigRequestPayload {
            node: node.to_vec(),
            interval_ms,
            revision,
            base_revision,
        }
    }

    #[test]
    fn local_status_transitions_waiting_live_stale() {
        let status = LocalStatus::new();
        let t0 = Instant::now();
        assert_eq!(status.label(t0), "waiting");
        status.note_commit(t0);
        assert_eq!(status.label(t0 + Duration::from_millis(4_999)), "live");
        assert_eq!(status.label(t0 + Duration::from_secs(5)), "stale");
        let t1 = t0 + Duration::from_secs(10);
        status.note_commit(t1);
        assert_eq!(status.label(t1), "live");
    }

    #[tokio::test]
    async fn status_reports_counts_nodes_timestamps_and_caps() {
        let caps = StoreCaps {
            max_pending_rows: 111,
            max_pending_bytes: 22222,
            max_history_rows: 33,
            max_history_bytes: 44444,
        };
        let expected_caps = StatusCaps {
            store_max_rows: 111,
            store_max_bytes: 22222,
            history_max_rows: 33,
            history_max_bytes: 44444,
        };

        let empty_dir = tempfile::tempdir().unwrap();
        let empty_state = api_state(open_store(&empty_dir, caps).await, caps);
        let response = status(State(empty_state)).await;
        let (code, cache, body) = response_parts(response).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(cache.as_deref(), Some("no-store"));
        let parsed: StatusResponse = serde_json::from_str(&body).unwrap();
        assert_eq!(
            parsed,
            StatusResponse {
                schema: 1,
                uplink: "offline".to_string(),
                pending: 0,
                uploaded: 0,
                history: 0,
                nodes: Vec::new(),
                last_ack_at_ms: None,
                last_received_at_ms: None,
                caps: expected_caps,
            }
        );

        let dir = tempfile::tempdir().unwrap();
        let mut store = open_store(&dir, caps).await;
        commit(&mut store, OTHER, record(2), 2200, 1_000, 1_100).await;
        commit(&mut store, NODE, record(1), 2100, 2_000, 2_100).await;
        commit(&mut store, NODE, record(3), 2300, 3_000, 3_100).await;
        store.ack(&NODE, &record(1).0, 4_000).await.unwrap();
        let state = api_state(store, caps);
        state.uplink.mark_reply(Instant::now());
        let response = status(State(state)).await;
        let (code, cache, body) = response_parts(response).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(cache.as_deref(), Some("no-store"));
        let parsed: StatusResponse = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed.schema, 1);
        assert_eq!(parsed.uplink, "online");
        assert_eq!(parsed.pending, 2);
        assert_eq!(parsed.uploaded, 1);
        assert_eq!(parsed.history, 3);
        assert_eq!(
            parsed.nodes,
            vec![NODE_HEX.to_string(), OTHER_HEX.to_string()]
        );
        assert_eq!(parsed.last_received_at_ms, Some(3_000));
        assert_eq!(parsed.last_ack_at_ms, Some(4_000));
        assert_eq!(parsed.caps, expected_caps);
    }

    #[tokio::test]
    async fn readings_returns_last_128_ascending_with_local_status() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open_store(&dir, StoreCaps::default()).await;
        for index in 0..130u32 {
            commit(
                &mut store,
                NODE,
                record_index(index),
                2400 + i16::try_from(index).unwrap(),
                1_000 + i64::from(index),
                2_000 + i64::from(index),
            )
            .await;
        }
        let state = api_state(store, StoreCaps::default());

        let response = readings(State(state.clone())).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
        assert_eq!(response.headers()["x-local-status"], "waiting");
        let (_, _, body) = response_parts(response).await;
        let parsed: Vec<Reading> = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed.len(), 128);
        assert_eq!(parsed.first().unwrap().record, record_index(2));
        assert_eq!(parsed.last().unwrap().record, record_index(129));
        assert_eq!(parsed[0].node, NodeId(NODE));
        assert_eq!(parsed[0].temperature_centi_c, 2402);
        assert!(
            parsed
                .windows(2)
                .all(|pair| pair[0].temperature_centi_c < pair[1].temperature_centi_c)
        );

        state.local.note_commit(Instant::now());
        let response = readings(State(state.clone())).await;
        assert_eq!(response.headers()["x-local-status"], "live");

        state
            .local
            .note_commit(Instant::now() - Duration::from_secs(5));
        let response = readings(State(state.clone())).await;
        assert_eq!(response.headers()["x-local-status"], "stale");
    }

    #[tokio::test]
    async fn config_returns_union_of_record_config_and_request_nodes() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open_store(&dir, StoreCaps::default()).await;
        commit(&mut store, NODE, record(1), 2100, 1_000, 1_100).await;
        assert!(
            store
                .record_desired_config(&OTHER, 3, 200, 2_000)
                .await
                .unwrap()
        );
        assert!(
            store
                .record_applied_config(&OTHER, 1, 1000, 2_100)
                .await
                .unwrap()
        );
        let rejected = store
            .insert_config_request(&OTHER, 1, 2, 500, 3_000)
            .await
            .unwrap();
        assert!(
            store
                .update_config_request(
                    rejected.id,
                    ConfigRequestState::RejectedStale,
                    "cloud revision 3 is newer",
                    3_500,
                )
                .await
                .unwrap()
        );
        let third = [3u8; 16];
        store
            .insert_config_request(&third, 0, 1, 250, 4_000)
            .await
            .unwrap();

        let state = api_state(store, StoreCaps::default());
        let response = config(State(state)).await;
        let (code, cache, body) = response_parts(response).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(cache.as_deref(), Some("no-store"));
        let parsed: ConfigResponse = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed.schema, 1);
        assert_eq!(parsed.nodes.len(), 3);
        assert_eq!(parsed.nodes[0], NodeConfigView::empty(NODE));
        assert_eq!(
            parsed.nodes[1],
            NodeConfigView {
                node: OTHER,
                desired: Some(ConfigSnapshot {
                    revision: 3,
                    interval_ms: 200,
                }),
                applied: Some(ConfigSnapshot {
                    revision: 1,
                    interval_ms: 1000,
                }),
                requests: vec![RequestView {
                    revision: 2,
                    base_revision: 1,
                    interval_ms: 500,
                    state: "rejected_stale".to_string(),
                    detail: "cloud revision 3 is newer".to_string(),
                    created_at_ms: 3_000,
                    updated_at_ms: 3_500,
                }],
            }
        );
        assert_eq!(
            parsed.nodes[2],
            NodeConfigView {
                node: third,
                desired: None,
                applied: None,
                requests: vec![RequestView {
                    revision: 1,
                    base_revision: 0,
                    interval_ms: 250,
                    state: "pending".to_string(),
                    detail: String::new(),
                    created_at_ms: 4_000,
                    updated_at_ms: 4_000,
                }],
            }
        );

        let value: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(value["schema"], 1);
        assert!(value["nodes"][1]["requests"][0].get("id").is_none());
        assert_eq!(value["nodes"][1]["requests"][0]["state"], "rejected_stale");
    }

    #[tokio::test]
    async fn config_request_derives_base_and_revision_and_inserts_pending_rows() {
        let dir = tempfile::tempdir().unwrap();
        let state = api_state(
            open_store(&dir, StoreCaps::default()).await,
            StoreCaps::default(),
        );

        // No cached config: base 0, revision 1.
        let response = request_config(
            State(state.clone()),
            Ok(Json(request_payload(NODE, 500, None, None))),
        )
        .await;
        let (code, cache, body) = response_parts(response).await;
        assert_eq!(code, StatusCode::ACCEPTED);
        assert_eq!(cache.as_deref(), Some("no-store"));
        let row: RequestRowView = serde_json::from_str(&body).unwrap();
        assert_eq!(row.id, 1);
        assert_eq!(row.node, NODE);
        assert_eq!(row.base_revision, 0);
        assert_eq!(row.revision, 1);
        assert_eq!(row.interval_ms, 500);
        assert_eq!(row.state, "pending");
        assert_eq!(row.detail, "");
        assert_eq!(row.created_at_ms, row.updated_at_ms);
        assert!(row.created_at_ms > 0);

        let pending = state
            .store
            .lock()
            .await
            .pending_config_requests()
            .await
            .unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, row.id);
        assert_eq!(pending[0].node_id, NODE);
        assert_eq!(pending[0].base_revision, 0);
        assert_eq!(pending[0].revision, 1);
        assert_eq!(pending[0].interval_ms, 500);
        assert_eq!(pending[0].state, ConfigRequestState::Pending);

        {
            let mut store = state.store.lock().await;
            store
                .record_desired_config(&NODE, 2, 500, 10)
                .await
                .unwrap();
            store
                .record_applied_config(&NODE, 1, 1000, 11)
                .await
                .unwrap();
        }

        // Desired 2, applied 1: base 2, revision max(2, 1) + 1 = 3.
        let response = request_config(
            State(state.clone()),
            Ok(Json(request_payload(NODE, 250, None, None))),
        )
        .await;
        let (code, _, body) = response_parts(response).await;
        assert_eq!(code, StatusCode::ACCEPTED);
        let row: RequestRowView = serde_json::from_str(&body).unwrap();
        assert_eq!((row.base_revision, row.revision), (2, 3));
        assert_eq!(row.interval_ms, 250);

        {
            let mut store = state.store.lock().await;
            store
                .record_applied_config(&NODE, 5, 125, 12)
                .await
                .unwrap();
        }

        // Applied 5 above desired 2: base 2, revision max(2, 5) + 1 = 6.
        let response = request_config(
            State(state.clone()),
            Ok(Json(request_payload(NODE, 250, None, None))),
        )
        .await;
        let (_, _, body) = response_parts(response).await;
        let row: RequestRowView = serde_json::from_str(&body).unwrap();
        assert_eq!((row.base_revision, row.revision), (2, 6));

        // Explicit base with omitted revision: base 1, revision max(1, 5) + 1 = 6.
        let response = request_config(
            State(state.clone()),
            Ok(Json(request_payload(NODE, 250, None, Some(1)))),
        )
        .await;
        let (_, _, body) = response_parts(response).await;
        let row: RequestRowView = serde_json::from_str(&body).unwrap();
        assert_eq!((row.base_revision, row.revision), (1, 6));

        // Explicit revision with omitted base: base 2 (cached desired), revision 9.
        let response = request_config(
            State(state.clone()),
            Ok(Json(request_payload(NODE, 250, Some(9), None))),
        )
        .await;
        let (_, _, body) = response_parts(response).await;
        let row: RequestRowView = serde_json::from_str(&body).unwrap();
        assert_eq!((row.base_revision, row.revision), (2, 9));

        // Both explicit: used unchanged.
        let response = request_config(
            State(state.clone()),
            Ok(Json(request_payload(NODE, 250, Some(9), Some(7)))),
        )
        .await;
        let (_, _, body) = response_parts(response).await;
        let row: RequestRowView = serde_json::from_str(&body).unwrap();
        assert_eq!((row.base_revision, row.revision), (7, 9));

        let rows = state.store.lock().await.config_requests().await.unwrap();
        assert_eq!(rows.len(), 6);
        assert!(
            rows.iter()
                .all(|row| row.state == ConfigRequestState::Pending)
        );
    }

    #[tokio::test]
    async fn config_request_rejects_overflow_and_invalid_values_with_400() {
        let dir = tempfile::tempdir().unwrap();
        let state = api_state(
            open_store(&dir, StoreCaps::default()).await,
            StoreCaps::default(),
        );
        {
            let mut store = state.store.lock().await;
            store
                .record_desired_config(&NODE, i64::from(u32::MAX), 500, 1)
                .await
                .unwrap();
        }
        let response = request_config(
            State(state.clone()),
            Ok(Json(request_payload(NODE, 250, None, None))),
        )
        .await;
        let (code, cache, body) = response_parts(response).await;
        assert_eq!(code, StatusCode::BAD_REQUEST);
        assert_eq!(cache.as_deref(), Some("no-store"));
        assert!(body.contains("overflow"), "{body}");
        assert!(
            state
                .store
                .lock()
                .await
                .config_requests()
                .await
                .unwrap()
                .is_empty()
        );

        {
            let mut store = state.store.lock().await;
            store
                .record_applied_config(&OTHER, i64::from(u32::MAX), 500, 1)
                .await
                .unwrap();
        }
        let response = request_config(
            State(state.clone()),
            Ok(Json(request_payload(OTHER, 250, None, None))),
        )
        .await;
        let (code, cache, _) = response_parts(response).await;
        assert_eq!(code, StatusCode::BAD_REQUEST);
        assert_eq!(cache.as_deref(), Some("no-store"));

        let invalid_cases = [
            ConfigRequestPayload {
                node: vec![1; 15],
                interval_ms: 250,
                revision: None,
                base_revision: None,
            },
            ConfigRequestPayload {
                node: vec![1; 17],
                interval_ms: 250,
                revision: None,
                base_revision: None,
            },
            request_payload(NODE, 0, None, None),
            request_payload(NODE, 250, Some(0), None),
        ];
        for payload in invalid_cases {
            let response = request_config(State(state.clone()), Ok(Json(payload))).await;
            let (code, cache, _) = response_parts(response).await;
            assert_eq!(code, StatusCode::BAD_REQUEST);
            assert_eq!(cache.as_deref(), Some("no-store"));
        }
        assert!(
            state
                .store
                .lock()
                .await
                .config_requests()
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn non_loopback_bind_addresses_are_rejected() {
        assert!(ensure_loopback("127.0.0.1:8083".parse().unwrap()).is_ok());
        assert!(ensure_loopback("[::1]:9000".parse().unwrap()).is_ok());
        for addr in ["0.0.0.0:8083", "192.168.1.5:8083", "[::]:8083"] {
            let error = ensure_loopback(addr.parse().unwrap()).unwrap_err();
            assert!(error.contains("loopback"), "{error}");
        }
    }

    #[test]
    fn missing_ui_index_fails_with_the_resolved_path() {
        let dir = tempfile::tempdir().unwrap();
        let ui_dir = dir.path().join("dist");
        let error = resolve_ui_dir(&ui_dir).unwrap_err();
        assert!(
            error.contains(&ui_dir.join("index.html").display().to_string()),
            "{error}"
        );
        assert!(error.contains("--ui-dir"), "{error}");

        std::fs::create_dir_all(&ui_dir).unwrap();
        let error = resolve_ui_dir(&ui_dir).unwrap_err();
        assert!(error.contains("index.html"), "{error}");
        assert!(error.contains(&ui_dir.display().to_string()), "{error}");

        std::fs::write(ui_dir.join("index.html"), "<html></html>").unwrap();
        assert_eq!(resolve_ui_dir(&ui_dir).unwrap(), ui_dir);
    }

    async fn spawn_app(
        state: ApiState,
        ui_dir: &Path,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router(state, ui_dir);
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (addr, handle)
    }

    async fn http_request(
        addr: std::net::SocketAddr,
        method: &str,
        path: &str,
        body: Option<&str>,
    ) -> (u16, BTreeMap<String, String>, String) {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let mut request =
            format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
        if let Some(body) = body {
            request.push_str("Content-Type: application/json\r\n");
            request.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        request.push_str("\r\n");
        if let Some(body) = body {
            request.push_str(body);
        }
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        let text = String::from_utf8(response).unwrap();
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let mut lines = head.lines();
        let status = lines
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        let headers = lines
            .filter_map(|line| {
                line.split_once(':')
                    .map(|(key, value)| (key.trim().to_ascii_lowercase(), value.trim().to_string()))
            })
            .collect();
        (status, headers, body.to_string())
    }

    #[tokio::test]
    async fn router_serves_static_index_and_maps_validation_errors_to_400() {
        let dir = tempfile::tempdir().unwrap();
        let ui_dir = dir.path().join("dist");
        std::fs::create_dir_all(&ui_dir).unwrap();
        std::fs::write(
            ui_dir.join("index.html"),
            "<!doctype html><title>Nixy Mobile Gateway</title>",
        )
        .unwrap();
        let state = api_state(
            open_store(&dir, StoreCaps::default()).await,
            StoreCaps::default(),
        );
        let (addr, handle) = spawn_app(state.clone(), &ui_dir).await;

        let (status, _, body) = http_request(addr, "GET", "/", None).await;
        assert_eq!(status, 200);
        assert!(body.contains("<title>Nixy Mobile Gateway</title>"));
        assert!(!body.contains("no-store"));

        let (status, headers, body) = http_request(addr, "GET", "/api/status", None).await;
        assert_eq!(status, 200);
        assert_eq!(
            headers.get("cache-control").map(String::as_str),
            Some("no-store")
        );
        let value: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(value["schema"], 1);

        let node_json = format!("[{}]", vec!["1"; 16].join(","));
        let invalid = [
            format!("{{\"node\":{node_json},\"interval_ms\":250,\"base_revision\":-1}}"),
            format!("{{\"node\":{node_json},\"interval_ms\":250,\"revision\":-2}}"),
            "{\"node\":[1,2],\"interval_ms\":250}".to_string(),
            format!("{{\"node\":{node_json},\"interval_ms\":0}}"),
            format!("{{\"node\":{node_json},\"interval_ms\":250,\"revision\":0}}"),
            "{\"node\":".to_string(),
            format!("{{\"node\":{node_json}}}"),
        ];
        for payload in invalid {
            let (status, headers, _) =
                http_request(addr, "POST", "/api/config/request", Some(&payload)).await;
            assert_eq!(status, 400, "payload: {payload}");
            assert_eq!(
                headers.get("cache-control").map(String::as_str),
                Some("no-store")
            );
        }
        assert!(
            state
                .store
                .lock()
                .await
                .config_requests()
                .await
                .unwrap()
                .is_empty()
        );

        let payload = format!("{{\"node\":{node_json},\"interval_ms\":250}}");
        let (status, headers, body) =
            http_request(addr, "POST", "/api/config/request", Some(&payload)).await;
        assert_eq!(status, 202);
        assert_eq!(
            headers.get("cache-control").map(String::as_str),
            Some("no-store")
        );
        let row: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(row["state"], "pending");
        assert_eq!(row["base_revision"], 0);
        assert_eq!(row["revision"], 1);

        handle.abort();
    }
}
