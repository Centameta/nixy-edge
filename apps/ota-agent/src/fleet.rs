//! Fleet Zenoh poller: heartbeat, update offer, and chunk download (M4-6).
//!
//! Every `--heartbeat-interval-ms` the agent queries `bench/gateway/ota` with
//! `op:"heartbeat"`. When the accepted reply offers an update, the package is
//! fetched with `op:"chunk"` base64 chunks and installed through the M4-5
//! state machine; the next heartbeat reports the resulting state. Heartbeats
//! go on as `activating` while a package is downloaded and installed. Failed
//! uplink attempts and chunk fetches retry with the 500 ms..5 s backoff,
//! logging `OTA uplink unavailable; retrying in <n> ms` at most once per
//! second.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde::Deserialize;
use serde_json::json;
use tokio::time::Instant;

use crate::install::{AgentConfig, AgentHandle, Logger, OfferDecision, OfferMeta, sha256_hex};
use crate::store::{AgentState, StateRow, Store};
use ota::PackageKind;

/// Zenoh key the fleet server serves OTA queries on (§4.3.1).
pub(crate) const FLEET_KEY: &str = "bench/gateway/ota";
/// JSON schema version of every OTA control message.
pub(crate) const SCHEMA: u32 = 1;
/// Query timeout for heartbeat and chunk queries (§4.3).
pub(crate) const QUERY_TIMEOUT: Duration = Duration::from_secs(2);
/// First backoff after a failed heartbeat or chunk fetch.
pub(crate) const INITIAL_BACKOFF: Duration = Duration::from_millis(500);
/// Longest backoff between attempts.
pub(crate) const MAX_BACKOFF: Duration = Duration::from_secs(5);
/// Minimum interval between `OTA uplink unavailable` log lines.
pub(crate) const UNAVAILABLE_LOG_INTERVAL: Duration = Duration::from_secs(1);
/// Fleet error replies in a row after which a download is given up.
pub(crate) const MAX_CHUNK_REFUSALS: u32 = 10;
/// Unanswered chunk queries in a row after which the agent returns to polling.
pub(crate) const MAX_CHUNK_TIMEOUTS: u32 = 10;
/// Largest legal chunk payload (`1..=65536` bytes, §4.3).
pub(crate) const MAX_CHUNK_SIZE: usize = 65_536;

/// Exponential backoff between attempts: 500 ms, 1 s, 2 s, 4 s, then 5 s.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Backoff {
    current: Duration,
}

impl Backoff {
    pub(crate) fn new() -> Self {
        Self {
            current: INITIAL_BACKOFF,
        }
    }

    pub(crate) fn current(&self) -> Duration {
        self.current
    }

    pub(crate) fn reset(&mut self) {
        self.current = INITIAL_BACKOFF;
    }

    pub(crate) fn advance(&mut self) {
        self.current = (self.current * 2).min(MAX_BACKOFF);
    }
}

impl Default for Backoff {
    fn default() -> Self {
        Self::new()
    }
}

/// Boxed future returned by [`FleetTransport::query`].
pub(crate) type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// One reply payload from `bench/gateway/ota`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TransportReply {
    Payload(Vec<u8>),
    Error,
}

/// Outcome of one Zenoh query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum QueryResult {
    Replies(Vec<TransportReply>),
    Failed,
}

/// Transport used by the fleet poller (fake in unit tests).
pub(crate) trait FleetTransport {
    fn query<'a>(&'a self, payload: &'a [u8]) -> BoxFuture<'a, QueryResult>;
}

/// Production transport: queries `bench/gateway/ota` on a Zenoh session.
pub(crate) struct ZenohTransport {
    session: zenoh::Session,
}

impl ZenohTransport {
    pub(crate) fn new(session: zenoh::Session) -> Self {
        Self { session }
    }
}

impl FleetTransport for ZenohTransport {
    fn query<'a>(&'a self, payload: &'a [u8]) -> BoxFuture<'a, QueryResult> {
        Box::pin(async move {
            let replies = match self
                .session
                .get(FLEET_KEY)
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
                    Ok(sample) => collected.push(TransportReply::Payload(
                        sample.payload().to_bytes().to_vec(),
                    )),
                    Err(_) => collected.push(TransportReply::Error),
                }
            }
            QueryResult::Replies(collected)
        })
    }
}

/// Update offer embedded in an accepted heartbeat reply (§4.3.1).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct UpdateOffer {
    pub sha256: String,
    pub kind: String,
    pub target: String,
    pub version: u32,
    pub label: String,
    pub size: u64,
    pub chunk_size: usize,
}

impl UpdateOffer {
    pub(crate) fn validate(&self) -> Result<(), String> {
        if !is_lower_hex_64(&self.sha256) {
            return Err("sha256 must be 64 lowercase hex characters".to_string());
        }
        PackageKind::parse(&self.kind).map_err(|error| error.to_string())?;
        if self.target.is_empty() || self.target.len() > 64 {
            return Err("target must be 1..=64 characters".to_string());
        }
        if self.version == 0 {
            return Err("version must be positive".to_string());
        }
        if self.label.is_empty() || self.label.len() > 64 {
            return Err("label must be 1..=64 characters".to_string());
        }
        if self.size == 0 {
            return Err("size must be positive".to_string());
        }
        if self.chunk_size == 0 || self.chunk_size > MAX_CHUNK_SIZE {
            return Err(format!("chunk_size must be 1..={MAX_CHUNK_SIZE}"));
        }
        Ok(())
    }
}

/// Parsed heartbeat reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HeartbeatReply {
    Accepted { update: Option<UpdateOffer> },
    Rejected { outcome: String, detail: String },
}

#[derive(Debug, Deserialize)]
struct HeartbeatReplyWire {
    schema: u32,
    outcome: String,
    #[serde(default)]
    update: Option<UpdateOffer>,
    #[serde(default)]
    detail: String,
}

/// Parses one `bench/gateway/ota` heartbeat reply payload. Returns `None` for
/// malformed JSON, unsupported schemas, or an invalid update offer.
pub(crate) fn parse_heartbeat_reply(payload: &[u8]) -> Option<HeartbeatReply> {
    let wire: HeartbeatReplyWire = serde_json::from_slice(payload).ok()?;
    if wire.schema != SCHEMA {
        return None;
    }
    if wire.outcome == "accepted" {
        if let Some(update) = &wire.update {
            update.validate().ok()?;
        }
        Some(HeartbeatReply::Accepted {
            update: wire.update,
        })
    } else {
        Some(HeartbeatReply::Rejected {
            outcome: wire.outcome,
            detail: wire.detail,
        })
    }
}

/// Picks the first accepted reply, falling back to the last explicit
/// `invalid`/`error` reply when none was accepted.
fn pick_heartbeat_reply(replies: &[TransportReply]) -> Option<HeartbeatReply> {
    let mut rejected = None;
    for reply in replies {
        let TransportReply::Payload(payload) = reply else {
            continue;
        };
        match parse_heartbeat_reply(payload) {
            Some(accepted @ HeartbeatReply::Accepted { .. }) => return Some(accepted),
            Some(other) => rejected = Some(other),
            None => {}
        }
    }
    rejected
}

#[derive(Debug, Deserialize)]
struct ChunkReplyWire {
    schema: u32,
    outcome: String,
    #[serde(default)]
    sha256: Option<String>,
    #[serde(default)]
    offset: Option<u64>,
    #[serde(default)]
    total_size: Option<u64>,
    #[serde(default)]
    data: Option<String>,
    #[serde(default)]
    detail: String,
}

/// Extracts and validates the base64 chunk for `offset` from the chunk query
/// replies: matching schema/sha256/offset/total_size, decodable data of
/// `1..=65536` bytes that fits `total_size`.
pub(crate) fn parse_chunk_reply(
    replies: &[TransportReply],
    sha256: &str,
    offset: u64,
    total_size: u64,
) -> Result<Vec<u8>, String> {
    let mut detail = String::from("no chunk reply");
    for reply in replies {
        let TransportReply::Payload(payload) = reply else {
            continue;
        };
        let Ok(wire) = serde_json::from_slice::<ChunkReplyWire>(payload) else {
            continue;
        };
        if wire.schema != SCHEMA {
            continue;
        }
        if wire.outcome != "chunk" {
            detail = if wire.detail.is_empty() {
                format!("fleet replied {}", wire.outcome)
            } else {
                format!("fleet replied {}: {}", wire.outcome, wire.detail)
            };
            continue;
        }
        if wire.sha256.as_deref() != Some(sha256)
            || wire.offset != Some(offset)
            || wire.total_size != Some(total_size)
        {
            detail = "chunk reply fields do not match the request".to_string();
            continue;
        }
        let Some(data) = wire.data else {
            detail = "chunk reply missing data".to_string();
            continue;
        };
        let Ok(bytes) = BASE64_STANDARD.decode(data) else {
            detail = "chunk data is not valid base64".to_string();
            continue;
        };
        if bytes.is_empty() || bytes.len() > MAX_CHUNK_SIZE {
            detail = format!("chunk length {} outside 1..={MAX_CHUNK_SIZE}", bytes.len());
            continue;
        }
        let Some(end) = offset.checked_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX)) else {
            detail = "chunk offset overflow".to_string();
            continue;
        };
        if end > total_size {
            detail = "chunk exceeds total_size".to_string();
            continue;
        }
        return Ok(bytes);
    }
    Err(detail)
}

/// True when `value` is exactly 64 lowercase hexadecimal characters.
pub(crate) fn is_lower_hex_64(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// State reported in one heartbeat request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HeartbeatView {
    pub version: u32,
    pub sha256: Option<String>,
    pub state: &'static str,
    pub detail: String,
    /// Package the reported `failed`, `rolled_back`, or `activating` state is
    /// about, so the fleet can tell it from the package it is rolling out.
    pub attempt_sha256: Option<String>,
}

/// Builds the heartbeat state for `state`.
///
/// A `failed`/`rolled_back` attempt outcome is reported once (until the fleet
/// accepts the heartbeat carrying it) so the fleet pauses the affected
/// rollout. Later heartbeats report the steady state — `active` at the
/// installed release, or `idle` — so a new rollout can still be offered.
/// `activating` is reported for as long as the activation is in progress.
pub(crate) fn heartbeat_view(
    state: &StateRow,
    last_reported: &Option<(AgentState, i64)>,
) -> (HeartbeatView, Option<(AgentState, i64)>) {
    let version = state
        .active
        .as_ref()
        .map(|release| release.version)
        .unwrap_or(0);
    let sha256 = state.active.as_ref().map(|release| release.sha256.clone());
    let key = (state.state, state.updated_at_ms);
    let report_outcome = matches!(state.state, AgentState::Failed | AgentState::RolledBack)
        && last_reported.as_ref() != Some(&key);
    let reported_state = if report_outcome {
        state.state.as_str()
    } else if state.state == AgentState::Activating {
        "activating"
    } else if state.active.is_some() {
        "active"
    } else {
        "idle"
    };
    let view = HeartbeatView {
        version,
        sha256,
        state: reported_state,
        detail: state.detail.clone(),
        attempt_sha256: (report_outcome || state.state == AgentState::Activating)
            .then(|| state.attempt.as_ref().map(|attempt| attempt.sha256.clone()))
            .flatten(),
    };
    (view, report_outcome.then_some(key))
}

fn build_heartbeat(config: &AgentConfig, view: &HeartbeatView) -> Option<Vec<u8>> {
    serde_json::to_vec(&json!({
        "schema": SCHEMA,
        "op": "heartbeat",
        "device_id": config.device_id,
        "kind": "pi-os",
        "target": config.target,
        "installed_version": view.version,
        "installed_sha256": view.sha256,
        "state": view.state,
        "detail": view.detail,
        "attempt_sha256": view.attempt_sha256,
    }))
    .ok()
}

/// Sends an `activating` heartbeat every `interval`, for as long as the caller
/// works on the offer for `sha256`. A download or health check can outlast the
/// fleet's heartbeat timeout, which would pause a healthy rollout.
///
/// Replies are ignored: the poller reports the outcome and handles offers.
async fn keep_alive<T: FleetTransport>(
    transport: &T,
    config: &AgentConfig,
    read_store: &Mutex<Store>,
    sha256: &str,
    interval: Duration,
) -> std::convert::Infallible {
    loop {
        tokio::time::sleep(interval).await;
        let state = read_store
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .state();
        let Ok(state) = state else { continue };
        let (view, _) = heartbeat_view(&state, &None);
        let view = HeartbeatView {
            state: AgentState::Activating.as_str(),
            detail: "updating".to_string(),
            attempt_sha256: Some(sha256.to_string()),
            ..view
        };
        if let Some(payload) = build_heartbeat(config, &view) {
            transport.query(&payload).await;
        }
    }
}

/// Fleet heartbeat+poll loop state.
pub(crate) struct FleetPoller {
    agent: Arc<AgentHandle>,
    read_store: Arc<Mutex<Store>>,
    config: AgentConfig,
    log: Logger,
    backoff: Backoff,
    last_unavailable_log: Option<Instant>,
    last_reported_outcome: Option<(AgentState, i64)>,
}

impl FleetPoller {
    pub(crate) fn new(
        agent: Arc<AgentHandle>,
        read_store: Arc<Mutex<Store>>,
        config: AgentConfig,
        log: Logger,
    ) -> Self {
        Self {
            agent,
            read_store,
            config,
            log,
            backoff: Backoff::new(),
            last_unavailable_log: None,
            last_reported_outcome: None,
        }
    }

    /// Runs one heartbeat+poll cycle and returns the delay before the next
    /// one: the heartbeat interval after a successful cycle, or the current
    /// backoff delay after an unavailable uplink.
    pub(crate) async fn poll_once<T: FleetTransport>(
        &mut self,
        transport: &T,
        interval: Duration,
    ) -> Duration {
        let state = match self.read_state() {
            Ok(state) => state,
            Err(error) => {
                (self.log)(&format!("OTA state store error: {error}"));
                return self.uplink_failed();
            }
        };
        let (view, outcome_key) = heartbeat_view(&state, &self.last_reported_outcome);
        let Some(payload) = build_heartbeat(&self.config, &view) else {
            return self.uplink_failed();
        };
        let reply = match transport.query(&payload).await {
            QueryResult::Replies(replies) => pick_heartbeat_reply(&replies),
            QueryResult::Failed => None,
        };
        let Some(HeartbeatReply::Accepted { update }) = reply else {
            return self.uplink_failed();
        };
        self.backoff.reset();
        self.last_unavailable_log = None;
        if let Some(key) = outcome_key {
            self.last_reported_outcome = Some(key);
        }
        (self.log)(&format!(
            "OTA heartbeat device={} version={} state={} detail={}",
            self.config.device_id, view.version, view.state, view.detail
        ));
        if let Some(offer) = update {
            (self.log)(&format!(
                "OTA update offered version={} sha256={}",
                offer.version, offer.sha256
            ));
            let config = self.config.clone();
            let read_store = Arc::clone(&self.read_store);
            let sha256 = offer.sha256.clone();
            tokio::select! {
                () = self.handle_offer(transport, offer) => {}
                never = keep_alive(transport, &config, &read_store, &sha256, interval) => {
                    match never {}
                }
            }
        }
        interval
    }

    /// Runs [`FleetPoller::poll_once`] forever, sleeping the returned delay.
    pub(crate) async fn run<T: FleetTransport>(&mut self, transport: &T, interval: Duration) {
        loop {
            let delay = self.poll_once(transport, interval).await;
            tokio::time::sleep(delay).await;
        }
    }

    fn read_state(&self) -> Result<StateRow, crate::store::StoreError> {
        let store = self
            .read_store
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        store.state()
    }

    fn uplink_failed(&mut self) -> Duration {
        let delay = self.backoff.current();
        self.log_unavailable(delay);
        self.backoff.advance();
        delay
    }

    fn log_unavailable(&mut self, delay: Duration) {
        let now = Instant::now();
        let should_log = self
            .last_unavailable_log
            .is_none_or(|last| now.saturating_duration_since(last) >= UNAVAILABLE_LOG_INTERVAL);
        if should_log {
            (self.log)(&format!(
                "OTA uplink unavailable; retrying in {} ms",
                delay.as_millis()
            ));
            self.last_unavailable_log = Some(now);
        }
    }

    async fn handle_offer<T: FleetTransport>(&mut self, transport: &T, offer: UpdateOffer) {
        let Ok(kind) = PackageKind::parse(&offer.kind) else {
            return;
        };
        let handle = Arc::clone(&self.agent);
        let target = offer.target.clone();
        let sha256 = offer.sha256.clone();
        let version = offer.version;
        let size = offer.size;
        let now_ms = crate::now_unix_ms();
        let decision = tokio::task::spawn_blocking(move || {
            let mut agent = handle.lock();
            let meta = OfferMeta {
                kind,
                target: &target,
                version,
                sha256: &sha256,
                size,
            };
            match agent.check_offer(&meta) {
                Ok(OfferDecision::Rejected(reason)) => {
                    agent.reject_offer(version, &sha256, reason, now_ms);
                    Some(OfferDecision::Rejected(reason))
                }
                Ok(OfferDecision::Have) => {
                    agent.mark_already_installed(version, &sha256, now_ms);
                    Some(OfferDecision::Have)
                }
                Ok(OfferDecision::Ready) => Some(OfferDecision::Ready),
                Err(_) => None,
            }
        })
        .await;
        let Ok(Some(OfferDecision::Ready)) = decision else {
            return;
        };
        let bytes = fetch_package(
            transport,
            &offer,
            &self.log,
            &mut self.backoff,
            &mut self.last_unavailable_log,
        )
        .await;
        let bytes = match bytes {
            Ok(bytes) => bytes,
            Err(FetchError::Unreachable) => {
                // Back to polling. The fleet offers the package again once it
                // hears from this device.
                (self.log)(&format!(
                    "OTA download stopped version={} reason=unreachable",
                    offer.version
                ));
                return;
            }
            Err(FetchError::Refused(detail)) => {
                (self.log)(&format!(
                    "OTA download failed version={}: {detail}",
                    offer.version
                ));
                let handle = Arc::clone(&self.agent);
                let now_ms = crate::now_unix_ms();
                let recorded = tokio::task::spawn_blocking(move || {
                    let mut agent = handle.lock();
                    agent.reject_offer(offer.version, &offer.sha256, "download_failed", now_ms);
                });
                if recorded.await.is_err() {
                    (self.log)("OTA rejection task failed");
                }
                return;
            }
        };
        let handle = Arc::clone(&self.agent);
        let now_ms = crate::now_unix_ms();
        let installed = tokio::task::spawn_blocking(move || {
            let mut agent = handle.lock();
            agent.install_package_bytes(&bytes, now_ms)
        })
        .await;
        if installed.is_err() {
            (self.log)("OTA install task failed");
        }
    }
}

/// Why a chunk or a whole download failed.
#[derive(Debug, Clone, PartialEq, Eq)]
enum FetchError {
    /// The fleet did not answer.
    Unreachable,
    /// The fleet answered, but not with the requested bytes.
    Refused(String),
}

/// Downloads the offered package chunk by chunk, retrying failures with the
/// 500 ms..5 s backoff (log throttled to once per second) from the last good
/// offset. Gives up after [`MAX_CHUNK_TIMEOUTS`] or [`MAX_CHUNK_REFUSALS`]
/// failures without progress.
async fn fetch_package<T: FleetTransport>(
    transport: &T,
    offer: &UpdateOffer,
    log: &Logger,
    backoff: &mut Backoff,
    last_unavailable_log: &mut Option<Instant>,
) -> Result<Vec<u8>, FetchError> {
    let mut out = Vec::new();
    let mut timeouts = 0;
    let mut refusals = 0;
    // Ends the download even when each attempt makes progress and then fails.
    let mut hash_mismatches = 0;
    loop {
        let before = out.len();
        let error = match fetch_rest(transport, offer, &mut out).await {
            Ok(()) if sha256_hex(&out) == offer.sha256 => {
                backoff.reset();
                *last_unavailable_log = None;
                return Ok(out);
            }
            Ok(()) => {
                out.clear();
                hash_mismatches += 1;
                FetchError::Refused("assembled package hash mismatch".to_string())
            }
            Err(error) => {
                if out.len() > before {
                    timeouts = 0;
                    refusals = 0;
                    backoff.reset();
                }
                error
            }
        };
        match &error {
            FetchError::Unreachable => timeouts += 1,
            FetchError::Refused(_) => refusals += 1,
        }
        if timeouts >= MAX_CHUNK_TIMEOUTS || refusals >= MAX_CHUNK_REFUSALS || hash_mismatches >= 3
        {
            backoff.reset();
            return Err(error);
        }
        let delay = backoff.current();
        let now = Instant::now();
        let should_log = last_unavailable_log
            .is_none_or(|last| now.saturating_duration_since(last) >= UNAVAILABLE_LOG_INTERVAL);
        if should_log {
            (log)(&format!(
                "OTA uplink unavailable; retrying in {} ms",
                delay.as_millis()
            ));
            *last_unavailable_log = Some(now);
        }
        backoff.advance();
        tokio::time::sleep(delay).await;
    }
}

/// Appends the chunks after `out` until it holds the whole package.
async fn fetch_rest<T: FleetTransport>(
    transport: &T,
    offer: &UpdateOffer,
    out: &mut Vec<u8>,
) -> Result<(), FetchError> {
    loop {
        let offset = u64::try_from(out.len()).unwrap_or(u64::MAX);
        if offset >= offer.size {
            return Ok(());
        }
        let request = json!({
            "schema": SCHEMA,
            "op": "chunk",
            "sha256": offer.sha256,
            "offset": offset,
        });
        let payload =
            serde_json::to_vec(&request).map_err(|error| FetchError::Refused(error.to_string()))?;
        let replies = match transport.query(&payload).await {
            QueryResult::Replies(replies) if !replies.is_empty() => replies,
            QueryResult::Replies(_) | QueryResult::Failed => return Err(FetchError::Unreachable),
        };
        let chunk = parse_chunk_reply(&replies, &offer.sha256, offset, offer.size)
            .map_err(FetchError::Refused)?;
        out.extend_from_slice(&chunk);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::install::{self, Agent, InstallOutcomeKind, Logger};
    use crate::store::Store;
    use std::collections::VecDeque;
    use std::sync::Mutex as StdMutex;

    fn test_trust_store() -> ota::TrustStore {
        let bytes = include_bytes!("../../../bench/fixtures/ota/test-trusted-keys.json");
        ota::TrustStore::from_json_bytes(bytes).unwrap()
    }

    fn fixture_bytes(name: &str) -> Vec<u8> {
        std::fs::read(format!("../../bench/fixtures/ota/{name}")).unwrap()
    }

    struct FakeFleet {
        replies: StdMutex<VecDeque<QueryResult>>,
        queries: StdMutex<Vec<Vec<u8>>>,
        /// Heartbeats sent while an offer was being handled.
        beats: StdMutex<Vec<serde_json::Value>>,
        /// How long each chunk query takes.
        chunk_delay: Duration,
    }

    impl FakeFleet {
        fn new(replies: Vec<QueryResult>) -> Self {
            Self {
                replies: StdMutex::new(VecDeque::from(replies)),
                queries: StdMutex::new(Vec::new()),
                beats: StdMutex::new(Vec::new()),
                chunk_delay: Duration::ZERO,
            }
        }

        fn queries(&self) -> Vec<Vec<u8>> {
            self.queries.lock().unwrap().clone()
        }
    }

    impl FleetTransport for FakeFleet {
        fn query<'a>(&'a self, payload: &'a [u8]) -> BoxFuture<'a, QueryResult> {
            let request: serde_json::Value = serde_json::from_slice(payload).unwrap();
            if request["detail"] == "updating" {
                self.beats.lock().unwrap().push(request);
                return Box::pin(async { accepted(None) });
            }
            let delay = if request["op"] == "chunk" {
                self.chunk_delay
            } else {
                Duration::ZERO
            };
            let result = {
                self.queries.lock().unwrap().push(payload.to_vec());
                self.replies
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or(QueryResult::Failed)
            };
            Box::pin(async move {
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                result
            })
        }
    }

    fn payload(value: serde_json::Value) -> TransportReply {
        TransportReply::Payload(serde_json::to_vec(&value).unwrap())
    }

    fn accepted(update: Option<serde_json::Value>) -> QueryResult {
        QueryResult::Replies(vec![payload(serde_json::json!({
            "schema": 1,
            "outcome": "accepted",
            "heartbeat": "online",
            "update": update,
        }))])
    }

    fn offer_json(bytes: &[u8], version: u32, chunk_size: usize) -> serde_json::Value {
        serde_json::json!({
            "sha256": sha256_hex(bytes),
            "kind": "pi-os",
            "target": "pi-gateway",
            "version": version,
            "label": format!("0.{version}.0"),
            "size": bytes.len(),
            "chunk_size": chunk_size,
        })
    }

    fn chunk_replies(bytes: &[u8], sha256: &str, chunk_size: usize) -> Vec<QueryResult> {
        let mut replies = Vec::new();
        let mut offset = 0;
        while offset < bytes.len() {
            let end = (offset + chunk_size).min(bytes.len());
            let data = BASE64_STANDARD.encode(&bytes[offset..end]);
            replies.push(QueryResult::Replies(vec![payload(serde_json::json!({
                "schema": 1,
                "outcome": "chunk",
                "sha256": sha256,
                "offset": offset,
                "total_size": bytes.len(),
                "data": data,
            }))]));
            offset = end;
        }
        replies
    }

    fn chunk_error(outcome: &str, detail: &str) -> QueryResult {
        QueryResult::Replies(vec![payload(serde_json::json!({
            "schema": 1,
            "outcome": outcome,
            "detail": detail,
        }))])
    }

    struct Fixture {
        dir: tempfile::TempDir,
        poller: FleetPoller,
        logs: Arc<StdMutex<Vec<String>>>,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let logs: Arc<StdMutex<Vec<String>>> = Arc::new(StdMutex::new(Vec::new()));
        let log: Logger = {
            let logs = Arc::clone(&logs);
            Arc::new(move |line: &str| logs.lock().unwrap().push(line.to_string()))
        };
        let root = dir.path().to_path_buf();
        install::prepare_directories(&root).unwrap();
        let config = AgentConfig {
            root: root.clone(),
            device_id: "pi-gateway-01".to_string(),
            target: "pi-gateway".to_string(),
            max_package_bytes: 67_108_864,
            health_timeout_ms: 5_000,
            restart_command: None,
        };
        let store = Store::open(root.join("ota.db"), &config.device_id, 1000).unwrap();
        let agent = Agent::new(config.clone(), store, test_trust_store(), Arc::clone(&log));
        let handle = Arc::new(AgentHandle::new(agent));
        let read_store = Arc::new(StdMutex::new(
            Store::open(root.join("ota.db"), &config.device_id, 1000).unwrap(),
        ));
        let poller = FleetPoller::new(handle, read_store, config, log);
        Fixture { dir, poller, logs }
    }

    fn log_text(logs: &Arc<StdMutex<Vec<String>>>) -> String {
        logs.lock().unwrap().join("\n")
    }

    fn state_row(
        state: AgentState,
        active: Option<(u32, &str)>,
        detail: &str,
        updated_at_ms: i64,
    ) -> StateRow {
        StateRow {
            device_id: "pi-gateway-01".to_string(),
            active: active.map(|(version, sha256)| crate::store::ReleaseVersion {
                version,
                sha256: sha256.to_string(),
            }),
            previous: None,
            failed: None,
            attempt: None,
            state,
            detail: detail.to_string(),
            updated_at_ms,
        }
    }

    #[test]
    fn backoff_sequence_caps_at_five_seconds() {
        let mut backoff = Backoff::new();
        assert_eq!(backoff.current(), INITIAL_BACKOFF);
        for expected in [1_000, 2_000, 4_000, 5_000, 5_000] {
            backoff.advance();
            assert_eq!(backoff.current(), Duration::from_millis(expected));
        }
        backoff.reset();
        assert_eq!(backoff.current(), INITIAL_BACKOFF);
    }

    #[test]
    fn heartbeat_view_reports_outcome_once_then_steady_state() {
        let sha = "a".repeat(64);
        let failed = state_row(
            AgentState::Failed,
            Some((1, &sha)),
            "rejected:wrong_target",
            2000,
        );
        let (view, key) = heartbeat_view(&failed, &None);
        assert_eq!(view.state, "failed");
        assert_eq!(view.version, 1);
        assert_eq!(view.sha256.as_deref(), Some(sha.as_str()));
        assert_eq!(view.detail, "rejected:wrong_target");
        assert_eq!(key, Some((AgentState::Failed, 2000)));
        // Once the outcome was reported, the device is steady-state active.
        let (view, key) = heartbeat_view(&failed, &Some((AgentState::Failed, 2000)));
        assert_eq!(view.state, "active");
        assert_eq!(key, None);
        // A newer outcome is reported again.
        let newer = state_row(
            AgentState::RolledBack,
            Some((1, &sha)),
            "health_check_failed",
            3000,
        );
        let (view, key) = heartbeat_view(&newer, &Some((AgentState::Failed, 2000)));
        assert_eq!(view.state, "rolled_back");
        assert_eq!(key, Some((AgentState::RolledBack, 3000)));
        // No active release: steady state is idle.
        let idle = state_row(AgentState::Failed, None, "rejected:wrong_target", 4000);
        let (view, _) = heartbeat_view(&idle, &Some((AgentState::Failed, 4000)));
        assert_eq!(view.state, "idle");
        assert_eq!(view.version, 0);
        assert!(view.sha256.is_none());
        // Activating is always reported as activating.
        let activating = state_row(AgentState::Activating, None, "", 5000);
        let (view, key) = heartbeat_view(&activating, &None);
        assert_eq!(view.state, "activating");
        assert_eq!(key, None);
        // Active is steady state.
        let active = state_row(AgentState::Active, Some((1, &sha)), "activated", 6000);
        let (view, key) = heartbeat_view(&active, &None);
        assert_eq!(view.state, "active");
        assert_eq!(key, None);
    }

    #[test]
    fn parse_heartbeat_reply_parses_accepted_updates_and_rejections() {
        let update = serde_json::json!({
            "sha256": "b".repeat(64),
            "kind": "pi-os",
            "target": "pi-gateway",
            "version": 2,
            "label": "0.3.0",
            "size": 12_345,
            "chunk_size": 16_384,
        });
        let raw = serde_json::to_vec(&serde_json::json!({
            "schema": 1,
            "outcome": "accepted",
            "heartbeat": "online",
            "update": update,
        }))
        .unwrap();
        match parse_heartbeat_reply(&raw) {
            Some(HeartbeatReply::Accepted {
                update: Some(offer),
            }) => {
                assert_eq!(offer.version, 2);
                assert_eq!(offer.label, "0.3.0");
                assert_eq!(offer.size, 12_345);
                assert_eq!(offer.chunk_size, 16_384);
                assert_eq!(offer.sha256, "b".repeat(64));
            }
            other => panic!("expected accepted update, got {other:?}"),
        }
        let raw = br#"{"schema":1,"outcome":"accepted","heartbeat":"online","update":null}"#;
        assert_eq!(
            parse_heartbeat_reply(raw),
            Some(HeartbeatReply::Accepted { update: None })
        );
        let raw = br#"{"schema":1,"outcome":"invalid","detail":"bad heartbeat"}"#;
        assert_eq!(
            parse_heartbeat_reply(raw),
            Some(HeartbeatReply::Rejected {
                outcome: "invalid".to_string(),
                detail: "bad heartbeat".to_string(),
            })
        );
        // Unsupported schema, malformed JSON, and an invalid offer are rejected.
        assert!(parse_heartbeat_reply(br#"{"schema":2,"outcome":"accepted"}"#).is_none());
        assert!(parse_heartbeat_reply(b"not json").is_none());
        let bad = serde_json::to_vec(&serde_json::json!({
            "schema": 1,
            "outcome": "accepted",
            "update": {"sha256": "abc", "kind": "pi-os", "target": "pi-gateway",
                       "version": 2, "label": "x", "size": 1, "chunk_size": 16384},
        }))
        .unwrap();
        assert!(parse_heartbeat_reply(&bad).is_none());
        let bad = serde_json::to_vec(&serde_json::json!({
            "schema": 1,
            "outcome": "accepted",
            "update": {"sha256": "b".repeat(64), "kind": "pi-os", "target": "pi-gateway",
                       "version": 2, "label": "x", "size": 1, "chunk_size": 0},
        }))
        .unwrap();
        assert!(parse_heartbeat_reply(&bad).is_none());
    }

    #[test]
    fn parse_chunk_reply_validates_fields_and_base64() {
        let sha = "c".repeat(64);
        let data = BASE64_STANDARD.encode(b"hello");
        let good = QueryResult::Replies(vec![payload(serde_json::json!({
            "schema": 1, "outcome": "chunk", "sha256": sha, "offset": 0,
            "total_size": 5, "data": data,
        }))]);
        let QueryResult::Replies(replies) = good else {
            panic!("expected replies");
        };
        assert_eq!(parse_chunk_reply(&replies, &sha, 0, 5).unwrap(), b"hello");
        assert!(parse_chunk_reply(&replies, &sha, 1, 5).is_err());
        assert!(parse_chunk_reply(&replies, &"d".repeat(64), 0, 5).is_err());
        assert!(parse_chunk_reply(&replies, &sha, 0, 6).is_err());
        let error = QueryResult::Replies(vec![payload(serde_json::json!({
            "schema": 1, "outcome": "not_found", "detail": "unknown package",
        }))]);
        let QueryResult::Replies(replies) = error else {
            panic!("expected replies");
        };
        let detail = parse_chunk_reply(&replies, &sha, 0, 5).unwrap_err();
        assert!(detail.contains("not_found"), "{detail}");
        let bad_b64 = QueryResult::Replies(vec![payload(serde_json::json!({
            "schema": 1, "outcome": "chunk", "sha256": sha, "offset": 0,
            "total_size": 5, "data": "!!!not-base64!!!",
        }))]);
        let QueryResult::Replies(replies) = bad_b64 else {
            panic!("expected replies");
        };
        assert!(parse_chunk_reply(&replies, &sha, 0, 5).is_err());
        let too_big = BASE64_STANDARD.encode(vec![0u8; MAX_CHUNK_SIZE + 1]);
        let big = QueryResult::Replies(vec![payload(serde_json::json!({
            "schema": 1, "outcome": "chunk", "sha256": sha, "offset": 0,
            "total_size": 100_000, "data": too_big,
        }))]);
        let QueryResult::Replies(replies) = big else {
            panic!("expected replies");
        };
        assert!(parse_chunk_reply(&replies, &sha, 0, 100_000).is_err());
        assert!(parse_chunk_reply(&[], &sha, 0, 5).is_err());
    }

    #[tokio::test]
    async fn poll_once_sends_heartbeat_and_logs_accepted_state() {
        let mut fx = fixture();
        let fake = FakeFleet::new(vec![accepted(None)]);
        let delay = fx.poller.poll_once(&fake, Duration::from_millis(100)).await;
        assert_eq!(delay, Duration::from_millis(100));
        let queries = fake.queries();
        assert_eq!(queries.len(), 1);
        let sent: serde_json::Value = serde_json::from_slice(&queries[0]).unwrap();
        assert_eq!(sent["schema"], 1);
        assert_eq!(sent["op"], "heartbeat");
        assert_eq!(sent["device_id"], "pi-gateway-01");
        assert_eq!(sent["kind"], "pi-os");
        assert_eq!(sent["target"], "pi-gateway");
        assert_eq!(sent["installed_version"], 0);
        assert!(sent["installed_sha256"].is_null());
        assert_eq!(sent["state"], "idle");
        assert_eq!(sent["detail"], "");
        assert!(
            log_text(&fx.logs)
                .contains("OTA heartbeat device=pi-gateway-01 version=0 state=idle detail=")
        );
    }

    #[tokio::test]
    async fn update_offer_downloads_chunks_installs_and_reports_next_heartbeat() {
        let mut fx = fixture();
        let bytes = fixture_bytes("pi-os-v1.nixyota");
        let sha = sha256_hex(&bytes);
        let offer = offer_json(&bytes, 1, 64);
        let mut replies = vec![accepted(Some(offer))];
        replies.extend(chunk_replies(&bytes, &sha, 64));
        let fake = FakeFleet::new(replies);
        let delay = fx.poller.poll_once(&fake, Duration::from_millis(100)).await;
        assert_eq!(delay, Duration::from_millis(100));
        // One heartbeat plus one chunk query per 64-byte slice.
        let expected_chunks = bytes.len().div_ceil(64);
        assert_eq!(fake.queries().len(), 1 + expected_chunks);
        let first_chunk: serde_json::Value = serde_json::from_slice(&fake.queries()[1]).unwrap();
        assert_eq!(first_chunk["op"], "chunk");
        assert_eq!(first_chunk["sha256"], sha);
        assert_eq!(first_chunk["offset"], 0);

        let state = fx.poller.read_state().unwrap();
        assert_eq!(state.state, AgentState::Active);
        assert_eq!(state.active.as_ref().unwrap().version, 1);
        assert_eq!(state.active.as_ref().unwrap().sha256, sha);
        let logs = log_text(&fx.logs);
        assert!(logs.contains(&format!("OTA update offered version=1 sha256={sha}")));
        assert!(logs.contains(&format!("OTA package verified version=1 sha256={sha}")));
        assert!(logs.contains("OTA activating version=1 previous=none"));
        assert!(logs.contains("OTA activated version=1 previous=none"));
        assert!(logs.contains("OTA heartbeat device=pi-gateway-01 version=0 state=idle detail="));

        // The next heartbeat reports the resulting active state.
        let fake = FakeFleet::new(vec![accepted(None)]);
        fx.poller.poll_once(&fake, Duration::from_millis(100)).await;
        let sent: serde_json::Value = serde_json::from_slice(&fake.queries()[0]).unwrap();
        assert_eq!(sent["installed_version"], 1);
        assert_eq!(sent["installed_sha256"], sha);
        assert_eq!(sent["state"], "active");
        assert_eq!(sent["detail"], "activated");
        assert!(log_text(&fx.logs).contains(
            "OTA heartbeat device=pi-gateway-01 version=1 state=active detail=activated"
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn chunk_errors_and_timeouts_retry_with_backoff_and_throttled_log() {
        let mut fx = fixture();
        let bytes = fixture_bytes("pi-os-v1.nixyota");
        let sha = sha256_hex(&bytes);
        let offer = offer_json(&bytes, 1, 4096);
        let mut replies = vec![accepted(Some(offer))];
        // Chunk 0: explicit error reply, then transport timeout, then another
        // error reply, then the real chunk and the rest of the package.
        replies.push(chunk_error("error", "storage failure"));
        replies.push(QueryResult::Failed);
        replies.push(chunk_error("invalid", "offset out of range"));
        replies.extend(chunk_replies(&bytes, &sha, 4096));
        let fake = FakeFleet::new(replies);
        let delay = fx.poller.poll_once(&fake, Duration::from_millis(100)).await;
        assert_eq!(delay, Duration::from_millis(100));
        let state = fx.poller.read_state().unwrap();
        assert_eq!(state.state, AgentState::Active);
        assert_eq!(state.active.as_ref().unwrap().version, 1);
        let logs = log_text(&fx.logs);
        let unavailable: Vec<_> = logs
            .lines()
            .filter(|line| line.starts_with("OTA uplink unavailable; retrying in "))
            .collect();
        // Attempts at t=0 (log 500 ms), t=500 ms (throttled), t=1.5 s (log 2000 ms).
        assert_eq!(
            unavailable,
            vec![
                "OTA uplink unavailable; retrying in 500 ms",
                "OTA uplink unavailable; retrying in 2000 ms",
            ],
            "{logs}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn heartbeats_go_on_during_a_long_download() {
        let mut fx = fixture();
        let bytes = fixture_bytes("pi-os-v1.nixyota");
        let sha = sha256_hex(&bytes);
        let chunk_size = 64;
        let mut replies = vec![accepted(Some(offer_json(&bytes, 1, chunk_size)))];
        replies.extend(chunk_replies(&bytes, &sha, chunk_size));
        let mut fake = FakeFleet::new(replies);
        fake.chunk_delay = Duration::from_secs(2);
        let started = Instant::now();
        fx.poller.poll_once(&fake, Duration::from_secs(1)).await;
        // Longer than the fleet's default 15 s heartbeat timeout.
        let elapsed = started.elapsed().as_secs();
        assert!(elapsed > 15, "download took {elapsed} s");
        let beats = fake.beats.lock().unwrap();
        assert!(beats.len() as u64 >= elapsed - 2, "{} beats", beats.len());
        assert_eq!(beats[0]["state"], "activating");
        assert_eq!(beats[0]["attempt_sha256"], sha);
        assert_eq!(fx.poller.read_state().unwrap().state, AgentState::Active);
    }

    #[tokio::test(start_paused = true)]
    async fn download_resumes_at_the_last_good_offset() {
        let mut fx = fixture();
        let bytes = fixture_bytes("pi-os-v1.nixyota");
        let sha = sha256_hex(&bytes);
        let mut replies = vec![accepted(Some(offer_json(&bytes, 1, 256)))];
        // Every chunk is lost once: restarting from 0 would never finish.
        for chunk in chunk_replies(&bytes, &sha, 256) {
            replies.push(QueryResult::Failed);
            replies.push(chunk);
        }
        let fake = FakeFleet::new(replies);
        fx.poller.poll_once(&fake, Duration::from_millis(100)).await;
        assert_eq!(fx.poller.read_state().unwrap().state, AgentState::Active);
    }

    #[tokio::test(start_paused = true)]
    async fn unreachable_fleet_ends_the_download_without_a_rejection() {
        let mut fx = fixture();
        let bytes = fixture_bytes("pi-os-v1.nixyota");
        let fake = FakeFleet::new(vec![accepted(Some(offer_json(&bytes, 1, 256)))]);
        fx.poller.poll_once(&fake, Duration::from_millis(100)).await;
        assert_eq!(fake.queries().len(), 1 + MAX_CHUNK_TIMEOUTS as usize);
        assert_eq!(fx.poller.read_state().unwrap().state, AgentState::Idle);
        assert!(log_text(&fx.logs).contains("OTA download stopped version=1 reason=unreachable"));
    }

    #[tokio::test(start_paused = true)]
    async fn refused_download_is_reported_as_failed() {
        let mut fx = fixture();
        let bytes = fixture_bytes("pi-os-v1.nixyota");
        let sha = sha256_hex(&bytes);
        let mut replies = vec![accepted(Some(offer_json(&bytes, 1, 256)))];
        for _ in 0..MAX_CHUNK_REFUSALS {
            replies.push(chunk_error("not_found", "unknown package"));
        }
        replies.push(accepted(None));
        let fake = FakeFleet::new(replies);
        fx.poller.poll_once(&fake, Duration::from_millis(100)).await;
        fx.poller.poll_once(&fake, Duration::from_millis(100)).await;
        let last = fake.queries().pop().unwrap();
        let sent: serde_json::Value = serde_json::from_slice(&last).unwrap();
        assert_eq!(sent["state"], "failed");
        assert_eq!(sent["detail"], "rejected:download_failed");
        assert_eq!(sent["attempt_sha256"], sha);
    }

    #[tokio::test(start_paused = true)]
    async fn heartbeat_failures_back_off_and_log_throttled() {
        let mut fx = fixture();
        let fake = FakeFleet::new(vec![
            QueryResult::Failed,
            QueryResult::Replies(vec![TransportReply::Error]),
            accepted(None),
        ]);
        let interval = Duration::from_millis(100);
        let first = fx.poller.poll_once(&fake, interval).await;
        assert_eq!(first, Duration::from_millis(500));
        tokio::time::sleep(first).await;
        let second = fx.poller.poll_once(&fake, interval).await;
        assert_eq!(second, Duration::from_millis(1_000));
        tokio::time::sleep(second).await;
        let third = fx.poller.poll_once(&fake, interval).await;
        assert_eq!(third, interval);
        let logs = log_text(&fx.logs);
        let unavailable: Vec<_> = logs
            .lines()
            .filter(|line| line.starts_with("OTA uplink unavailable; retrying in "))
            .collect();
        // t=0 logs 500 ms; t=500 ms is inside the one-second throttle window.
        assert_eq!(
            unavailable,
            vec!["OTA uplink unavailable; retrying in 500 ms"]
        );
        assert!(logs.contains("OTA heartbeat device=pi-gateway-01 version=0 state=idle detail="));
        // A rejected heartbeat reply (outcome invalid) is also a failure.
        let fake = FakeFleet::new(vec![QueryResult::Replies(vec![payload(
            serde_json::json!({"schema": 1, "outcome": "invalid", "detail": "bad"}),
        )])]);
        let delay = fx.poller.poll_once(&fake, interval).await;
        assert_eq!(delay, Duration::from_millis(500));
    }

    #[tokio::test]
    async fn rejected_offer_records_rejection_and_reports_failed_once() {
        let mut fx = fixture();
        let bytes = fixture_bytes("pi-os-v3-wrong-target.nixyota");
        let sha = sha256_hex(&bytes);
        let offer = serde_json::json!({
            "sha256": sha,
            "kind": "pi-os",
            "target": "pi-gateway-02",
            "version": 3,
            "label": "0.3.0",
            "size": bytes.len(),
            "chunk_size": 16384,
        });
        let fake = FakeFleet::new(vec![accepted(Some(offer)), accepted(None), accepted(None)]);
        fx.poller.poll_once(&fake, Duration::from_millis(100)).await;
        // No chunk queries were issued for a rejected offer.
        assert_eq!(fake.queries().len(), 1);
        let state = fx.poller.read_state().unwrap();
        assert_eq!(state.state, AgentState::Failed);
        assert_eq!(state.detail, "rejected:wrong_target");
        assert_eq!(state.failed, None);
        assert_eq!(state.attempt.as_ref().unwrap().version, 3);
        assert!(log_text(&fx.logs).contains(&format!(
            "OTA package rejected version=3 sha256={sha} reason=wrong_target"
        )));
        // Next heartbeat reports the failed outcome once.
        fx.poller.poll_once(&fake, Duration::from_millis(100)).await;
        let sent: serde_json::Value = serde_json::from_slice(&fake.queries()[1]).unwrap();
        assert_eq!(sent["state"], "failed");
        assert_eq!(sent["detail"], "rejected:wrong_target");
        assert_eq!(sent["installed_version"], 0);
        assert_eq!(sent["attempt_sha256"], sha);
        // Later heartbeats report the steady state (idle, nothing installed).
        fx.poller.poll_once(&fake, Duration::from_millis(100)).await;
        let sent: serde_json::Value = serde_json::from_slice(&fake.queries()[2]).unwrap();
        assert_eq!(sent["state"], "idle");
        assert_eq!(sent["detail"], "rejected:wrong_target");
        assert_eq!(sent["attempt_sha256"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn already_installed_offer_is_acknowledged_without_chunks() {
        let mut fx = fixture();
        let bytes = fixture_bytes("pi-os-v1.nixyota");
        let sha = sha256_hex(&bytes);
        let mut replies = vec![accepted(Some(offer_json(&bytes, 1, 16_384)))];
        replies.extend(chunk_replies(&bytes, &sha, 16_384));
        let fake = FakeFleet::new(replies);
        fx.poller.poll_once(&fake, Duration::from_millis(100)).await;
        let state = fx.poller.read_state().unwrap();
        assert_eq!(state.state, AgentState::Active);
        // A second offer of the same package is already installed.
        let fake = FakeFleet::new(vec![
            accepted(Some(offer_json(&bytes, 1, 16_384))),
            accepted(None),
        ]);
        fx.poller.poll_once(&fake, Duration::from_millis(100)).await;
        assert_eq!(fake.queries().len(), 1, "no chunk queries for have");
        let state = fx.poller.read_state().unwrap();
        assert_eq!(state.state, AgentState::Active);
        assert_eq!(state.detail, "already_installed");
        let logs = log_text(&fx.logs);
        assert!(logs.contains(&format!("OTA already installed version=1 sha256={sha}")));
        fx.poller.poll_once(&fake, Duration::from_millis(100)).await;
        let sent: serde_json::Value = serde_json::from_slice(&fake.queries()[1]).unwrap();
        assert_eq!(sent["state"], "active");
        assert_eq!(sent["detail"], "already_installed");
        assert_eq!(sent["installed_version"], 1);
    }

    #[tokio::test]
    async fn bad_health_offer_rolls_back_and_reports_outcome_once() {
        let mut fx = fixture();
        let v1 = fixture_bytes("pi-os-v1.nixyota");
        let sha1 = sha256_hex(&v1);
        let mut replies = vec![accepted(Some(offer_json(&v1, 1, 16_384)))];
        replies.extend(chunk_replies(&v1, &sha1, 16_384));
        let fake = FakeFleet::new(replies);
        fx.poller.poll_once(&fake, Duration::from_millis(100)).await;
        let v4 = fixture_bytes("pi-os-v4-bad-health.nixyota");
        let sha4 = sha256_hex(&v4);
        let mut replies = vec![accepted(Some(offer_json(&v4, 4, 16_384)))];
        replies.extend(chunk_replies(&v4, &sha4, 16_384));
        let fake = FakeFleet::new(replies);
        fx.poller.poll_once(&fake, Duration::from_millis(100)).await;
        let state = fx.poller.read_state().unwrap();
        assert_eq!(state.state, AgentState::RolledBack);
        assert_eq!(state.active.as_ref().unwrap().version, 1);
        assert_eq!(state.failed.as_ref().unwrap().version, 4);
        let fake = FakeFleet::new(vec![accepted(None), accepted(None)]);
        fx.poller.poll_once(&fake, Duration::from_millis(100)).await;
        let sent: serde_json::Value = serde_json::from_slice(&fake.queries()[0]).unwrap();
        assert_eq!(sent["state"], "rolled_back");
        assert_eq!(sent["detail"], "health_check_failed");
        assert_eq!(sent["installed_version"], 1);
        assert_eq!(sent["installed_sha256"], sha1);
        fx.poller.poll_once(&fake, Duration::from_millis(100)).await;
        let sent: serde_json::Value = serde_json::from_slice(&fake.queries()[1]).unwrap();
        assert_eq!(sent["state"], "active");
        assert_eq!(sent["installed_version"], 1);
        let logs = log_text(&fx.logs);
        assert!(logs.contains("OTA rolled back version=4 previous=1 reason=health_check_failed"));
    }

    #[tokio::test]
    async fn install_package_bytes_rejects_unparseable_package() {
        let fx = fixture();
        let outcome = fx
            .poller
            .agent
            .lock()
            .install_package_bytes(b"not a package", 2000);
        assert_eq!(outcome.outcome, InstallOutcomeKind::Rejected);
        assert_eq!(outcome.reason, "bad_manifest");
        assert_eq!(outcome.version, 0);
        let state = fx.poller.read_state().unwrap();
        assert_eq!(state.state, AgentState::Failed);
        assert_eq!(state.detail, "rejected:bad_manifest");
        assert!(state.failed.is_none());
        assert!(log_text(&fx.logs).contains(&format!(
            "OTA package rejected version=0 sha256={} reason=bad_manifest",
            sha256_hex(b"not a package")
        )));
        // The fixture directory is kept alive until the poller is dropped.
        assert!(fx.dir.path().exists());
    }
}
