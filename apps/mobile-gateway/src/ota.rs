//! OTA package verification and mobile-assisted delivery (M4-9).
//!
//! `POST /api/ota/packages` verifies a raw `NIXYOTA1` package with the
//! configured trusted keys before caching it; this module owns that
//! verification and the [`OtaState`] shared with the HTTP API and the delivery
//! task. The delivery task processes pending `ota_deliveries` rows
//! oldest-first over the device queryable `bench/device/ota`:
//!
//! 1. `begin` with the cached package metadata;
//! 2. `chunk` queries in `--ota-chunk-size` steps (base64 payloads);
//! 3. `commit`, whose reply is the only thing that moves a row out of
//!    `pending` (`ack-after-commit`), recording `detail`,
//!    `active_version`, and `active_sha256` from that reply;
//! 4. `delivery_ack` reports on `bench/gateway/ota` for terminal rows whose
//!    `reported_at_ms` is still NULL, retrying until the fleet server replies
//!    `{"outcome":"accepted"}`.
//!
//! A chunk error restarts the delivery from `begin`; timeouts, malformed
//! replies, and a device that cannot take the package right now (`busy`) leave
//! the row `pending` and retry with the M3 backoff
//! (`500 ms -> 1 s -> 2 s -> 4 s -> 5 s`), logging at most once per second.
//! A device that does not take its delivery holds up only its own deliveries.

use std::collections::BTreeSet;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ::ota::{Package, TrustStore};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::sync::Notify;

use crate::store::{
    Logger, OtaDeliveryRow, OtaDeliveryState, OtaDeliveryUpdate, OtaPackageRow, StoreError,
};
use crate::uplink::Backoff;
use crate::{SharedStore, now_unix_ms};

/// JSON schema version of every OTA control message (§4.3).
pub(crate) const OTA_SCHEMA: u32 = 1;
/// Zenoh key the Pi `ota-agent` serves delivery queries on (§4.3.2).
pub(crate) const DEVICE_KEY: &str = "bench/device/ota";
/// Zenoh key the fleet server serves OTA queries on (§4.3.1).
pub(crate) const FLEET_KEY: &str = "bench/gateway/ota";
/// Default total cached package-byte cap (`--ota-max-bytes`, 64 MiB).
pub(crate) const DEFAULT_OTA_MAX_BYTES: usize = 67_108_864;
/// Default chunk size in bytes (`--ota-chunk-size`).
pub(crate) const DEFAULT_OTA_CHUNK_SIZE: usize = 16_384;
/// Largest legal chunk size (`--ota-chunk-size` allowed `1..=65536`).
pub(crate) const MAX_OTA_CHUNK_SIZE: usize = 65_536;
/// Query timeout for delivery and report queries (§4.3, 2 s).
pub(crate) const QUERY_TIMEOUT: Duration = Duration::from_secs(2);
/// Minimum interval between `OTA delivery pending` / `OTA report pending`
/// log lines.
pub(crate) const PENDING_LOG_INTERVAL: Duration = Duration::from_secs(1);
/// Maximum chunk-error restarts from `begin` in one delivery attempt.
pub(crate) const MAX_CHUNK_RESTARTS: usize = 3;

/// Loads and validates a trusted-key JSON file (`1..=4` entries).
pub(crate) fn load_trust_store(path: &Path) -> Result<TrustStore, String> {
    let bytes = std::fs::read(path).map_err(|error| {
        format!(
            "failed to read OTA trusted keys {}: {error}",
            path.display()
        )
    })?;
    TrustStore::from_json_bytes(&bytes)
        .map_err(|error| format!("invalid OTA trusted keys {}: {error}", path.display()))
}

/// Encodes bytes as lowercase hex SHA-256.
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Shared OTA configuration and wake signal.
///
/// OTA is enabled only when `--ota-trusted-keys` was supplied; otherwise
/// [`OtaState::enabled`] is false, the HTTP OTA endpoints return
/// `503 ota_disabled`, `GET /api/ota` reports `enabled:false`, and the
/// delivery task does not run.
pub(crate) struct OtaState {
    trust_store: Option<TrustStore>,
    max_bytes: usize,
    chunk_size: usize,
    wake: Arc<Notify>,
}

impl OtaState {
    /// Builds OTA state from the loaded trust store and tuning flags.
    pub(crate) fn new(
        trust_store: Option<TrustStore>,
        max_bytes: usize,
        chunk_size: usize,
    ) -> Self {
        Self {
            trust_store,
            max_bytes,
            chunk_size,
            wake: Arc::new(Notify::new()),
        }
    }

    /// Builds disabled OTA state with the default caps (used by tests that do
    /// not configure OTA).
    pub(crate) fn disabled() -> Self {
        Self::new(None, DEFAULT_OTA_MAX_BYTES, DEFAULT_OTA_CHUNK_SIZE)
    }

    /// Returns `true` when trusted keys are configured.
    pub(crate) fn enabled(&self) -> bool {
        self.trust_store.is_some()
    }

    /// Returns the loaded trust store, if any.
    pub(crate) fn trust_store(&self) -> Option<&TrustStore> {
        self.trust_store.as_ref()
    }

    /// Returns the configured total package-byte cap (`--ota-max-bytes`).
    pub(crate) fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Returns the configured chunk size (`--ota-chunk-size`).
    pub(crate) fn chunk_size(&self) -> usize {
        self.chunk_size
    }

    /// Returns the wake signal the delivery task awaits when idle.
    pub(crate) fn wake(&self) -> Arc<Notify> {
        Arc::clone(&self.wake)
    }

    /// Wakes the delivery task after a new pending delivery is queued.
    pub(crate) fn notify(&self) {
        self.wake.notify_one();
    }
}

/// Verified package metadata extracted from a `NIXYOTA1` package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VerifiedPackage {
    /// SHA-256 of the full package bytes (64 lowercase hex).
    pub sha256: String,
    /// Package kind (`pi-os` or `stm32-node`).
    pub kind: String,
    /// Package target.
    pub target: String,
    /// Monotonic release version.
    pub version: u32,
    /// Human-readable label.
    pub label: String,
    /// Package byte length.
    pub size: u64,
}

/// Why [`verify_package`] rejected an upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PackageUploadError {
    /// The body exceeds the configured cap (`413 too_large`).
    TooLarge(String),
    /// The container, signature, manifest, or payload is invalid (`400`).
    Invalid(String),
}

/// Verifies raw `NIXYOTA1` bytes with `trust_store` before caching them.
///
/// The signature, manifest schema/fields, and payload hashes are checked
/// exactly as the Pi will check them; the gateway never re-signs and never
/// verifies on behalf of the Pi.
pub(crate) fn verify_package(
    bytes: &[u8],
    max_bytes: usize,
    trust_store: &TrustStore,
) -> Result<VerifiedPackage, PackageUploadError> {
    if bytes.len() > max_bytes {
        return Err(PackageUploadError::TooLarge(format!(
            "package exceeds {max_bytes} bytes"
        )));
    }
    let package = Package::parse_with_limit(bytes, max_bytes)
        .map_err(|error| PackageUploadError::Invalid(error.to_string()))?;
    package
        .verify(trust_store)
        .map_err(|error| PackageUploadError::Invalid(error.to_string()))?;
    let manifest = package.manifest();
    let size = u64::try_from(bytes.len())
        .map_err(|_| PackageUploadError::Invalid("package is too large".to_string()))?;
    Ok(VerifiedPackage {
        sha256: sha256_hex(bytes),
        kind: manifest.kind().as_str().to_string(),
        target: manifest.target().to_string(),
        version: manifest.version(),
        label: manifest.label().to_string(),
        size,
    })
}

/// Boxed future returned by [`OtaTransport::query`].
pub(crate) type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// One reply payload from an OTA queryable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TransportReply {
    /// A reply payload.
    Payload(Vec<u8>),
    /// The peer returned an error reply.
    Error,
}

/// Outcome of one Zenoh query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum QueryResult {
    /// The query completed and yielded these replies (possibly none).
    Replies(Vec<TransportReply>),
    /// The query could not be issued (transport error).
    Failed,
}

/// Transport used by the delivery task (fake in unit tests).
pub(crate) trait OtaTransport {
    /// Sends `payload` on `key` and collects the replies within the timeout.
    fn query<'a>(&'a self, key: &'a str, payload: &'a [u8]) -> BoxFuture<'a, QueryResult>;
}

/// Production [`OtaTransport`]: queries `bench/device/ota` or
/// `bench/gateway/ota` on a Zenoh session with a 2 s timeout.
pub(crate) struct ZenohOtaTransport<'a> {
    session: &'a zenoh::Session,
}

impl<'a> ZenohOtaTransport<'a> {
    /// Wraps a Zenoh session as an OTA transport.
    pub(crate) fn new(session: &'a zenoh::Session) -> Self {
        Self { session }
    }
}

impl OtaTransport for ZenohOtaTransport<'_> {
    fn query<'a>(&'a self, key: &'a str, payload: &'a [u8]) -> BoxFuture<'a, QueryResult> {
        Box::pin(async move {
            let replies = match self
                .session
                .get(key)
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

/// Reply fields shared by the device and fleet OTA queryables.
#[derive(Debug, Clone, Deserialize)]
struct OtaReply {
    schema: u32,
    outcome: String,
    #[serde(default)]
    reason: String,
    #[serde(default)]
    detail: String,
    #[serde(default)]
    active_version: Option<u32>,
    #[serde(default)]
    active_sha256: Option<String>,
    #[serde(default)]
    received: Option<u64>,
}

fn parse_reply(result: &QueryResult) -> Option<OtaReply> {
    let QueryResult::Replies(replies) = result else {
        return None;
    };
    for reply in replies {
        let TransportReply::Payload(payload) = reply else {
            continue;
        };
        if let Ok(parsed) = serde_json::from_slice::<OtaReply>(payload)
            && parsed.schema == OTA_SCHEMA
        {
            return Some(parsed);
        }
    }
    None
}

fn active_fields(reply: &OtaReply) -> (Option<u32>, Option<String>) {
    let version = reply.active_version.filter(|version| *version > 0);
    let sha256 = reply
        .active_sha256
        .clone()
        .filter(|sha256| !sha256.is_empty());
    (version, sha256)
}

/// Result of one `deliver_next` attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DeliveryAttempt {
    /// The oldest pending delivery reached a terminal state (or was gone).
    Terminal,
    /// The oldest pending delivery is still pending; retry after `retry_in`.
    Pending {
        /// Delay before the next attempt.
        retry_in: Duration,
    },
    /// No pending deliveries.
    Idle,
}

/// Result of one `report_next` attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReportAttempt {
    /// One unreported terminal delivery was accepted by the fleet server.
    Reported,
    /// The oldest unreported terminal delivery was not accepted; retry after
    /// `retry_in`.
    Pending {
        /// Delay before the next report attempt.
        retry_in: Duration,
    },
    /// No unreported terminal deliveries.
    Idle,
}

enum AttemptOutcome {
    Terminal {
        state: OtaDeliveryState,
        detail: String,
        active_version: Option<u32>,
        active_sha256: Option<String>,
    },
    ChunkError,
    Pending,
}

enum ChunkOutcome {
    Complete,
    Restart,
    Pending,
}

/// State machine for the mobile-assisted delivery task.
pub(crate) struct DeliveryTask {
    store: SharedStore,
    log: Logger,
    chunk_size: usize,
    delivery_backoff: Backoff,
    last_delivery_log: Option<Instant>,
    report_backoff: Backoff,
    last_report_log: Option<Instant>,
}

impl DeliveryTask {
    /// Builds a delivery task over the shared store with `chunk_size` bytes
    /// per chunk query.
    pub(crate) fn new(store: SharedStore, log: Logger, chunk_size: usize) -> Self {
        Self {
            store,
            log,
            chunk_size: chunk_size.max(1),
            delivery_backoff: Backoff::new(),
            last_delivery_log: None,
            report_backoff: Backoff::new(),
            last_report_log: None,
        }
    }

    /// Processes the oldest pending delivery whose device is not in `waiting`:
    /// `begin`, chunks, `commit`. A delivery that stays pending adds its device
    /// to `waiting`, so that the next call serves another device.
    ///
    /// A terminal state is recorded only from the Pi's reply (`have` or
    /// `rejected` on `begin`, or `installed`/`rolled_back`/`failed`/`rejected`
    /// on `commit`), and only when trying again cannot help (see
    /// [`is_transient`]). Timeouts and malformed replies leave the row `pending`
    /// and return [`DeliveryAttempt::Pending`] with the next backoff delay; a
    /// chunk error restarts from `begin`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when reading or updating the store fails.
    pub(crate) async fn deliver_next(
        &mut self,
        transport: &impl OtaTransport,
        now: Instant,
        waiting: &mut BTreeSet<String>,
    ) -> Result<DeliveryAttempt, StoreError> {
        let pending = {
            let store = self.store.lock().await;
            store.pending_ota_deliveries().await?
        };
        let Some(row) = pending
            .into_iter()
            .find(|row| !waiting.contains(&row.device_id))
        else {
            return Ok(DeliveryAttempt::Idle);
        };
        let attempt = self.deliver(transport, now, &row).await?;
        if matches!(attempt, DeliveryAttempt::Pending { .. }) {
            waiting.insert(row.device_id);
        }
        Ok(attempt)
    }

    async fn deliver(
        &mut self,
        transport: &impl OtaTransport,
        now: Instant,
        row: &OtaDeliveryRow,
    ) -> Result<DeliveryAttempt, StoreError> {
        let package = {
            let store = self.store.lock().await;
            store.ota_package(&row.sha256).await?
        };
        let Some(package) = package else {
            return Ok(self.pending(row, now));
        };
        let mut restarts = 0usize;
        loop {
            match self.attempt(transport, row, &package).await {
                AttemptOutcome::Terminal {
                    state,
                    detail,
                    active_version,
                    active_sha256,
                } => {
                    // `None` when the delivery was cancelled in the meantime.
                    {
                        let mut store = self.store.lock().await;
                        store
                            .finish_ota_delivery(
                                row.id,
                                &OtaDeliveryUpdate {
                                    state,
                                    detail: &detail,
                                    active_version,
                                    active_sha256: active_sha256.as_deref(),
                                    updated_at_ms: now_unix_ms(),
                                },
                            )
                            .await?;
                    }
                    (self.log)(&format!(
                        "OTA delivery device={} version={} outcome={}",
                        row.device_id,
                        row.version,
                        state.as_str()
                    ));
                    self.delivery_backoff.reset();
                    self.last_delivery_log = None;
                    return Ok(DeliveryAttempt::Terminal);
                }
                AttemptOutcome::ChunkError => {
                    restarts += 1;
                    if restarts > MAX_CHUNK_RESTARTS {
                        return Ok(self.pending(row, now));
                    }
                }
                AttemptOutcome::Pending => return Ok(self.pending(row, now)),
            }
        }
    }

    async fn attempt(
        &self,
        transport: &impl OtaTransport,
        row: &OtaDeliveryRow,
        package: &OtaPackageRow,
    ) -> AttemptOutcome {
        let meta = &package.meta;
        let begin = json!({
            "schema": OTA_SCHEMA,
            "op": "begin",
            "device_id": row.device_id.as_str(),
            "sha256": row.sha256.as_str(),
            "kind": meta.kind.as_str(),
            "target": meta.target.as_str(),
            "version": row.version,
            "label": meta.label.as_str(),
            "size": meta.size,
        });
        let result = transport
            .query(DEVICE_KEY, begin.to_string().as_bytes())
            .await;
        let Some(reply) = parse_reply(&result) else {
            return AttemptOutcome::Pending;
        };
        match reply.outcome.as_str() {
            "have" => {
                let (active_version, active_sha256) = active_fields(&reply);
                return AttemptOutcome::Terminal {
                    state: OtaDeliveryState::Installed,
                    detail: reply.detail,
                    active_version,
                    active_sha256,
                };
            }
            "rejected" if is_transient(&reply.reason) => return AttemptOutcome::Pending,
            "rejected" => {
                let (active_version, active_sha256) = active_fields(&reply);
                let detail = if reply.reason.is_empty() {
                    reply.detail
                } else {
                    reply.reason
                };
                return AttemptOutcome::Terminal {
                    state: OtaDeliveryState::Failed,
                    detail,
                    active_version,
                    active_sha256,
                };
            }
            "ready" => {}
            _ => return AttemptOutcome::Pending,
        }

        match self.send_chunks(transport, row, &package.package).await {
            ChunkOutcome::Complete => {}
            ChunkOutcome::Restart => return AttemptOutcome::ChunkError,
            ChunkOutcome::Pending => return AttemptOutcome::Pending,
        }

        let commit = json!({
            "schema": OTA_SCHEMA,
            "op": "commit",
            "device_id": row.device_id.as_str(),
            "sha256": row.sha256.as_str(),
        });
        let result = transport
            .query(DEVICE_KEY, commit.to_string().as_bytes())
            .await;
        let Some(reply) = parse_reply(&result) else {
            return AttemptOutcome::Pending;
        };
        let state = match reply.outcome.as_str() {
            "installed" => OtaDeliveryState::Installed,
            "rolled_back" => OtaDeliveryState::RolledBack,
            // The device lost the session or the bytes: start over.
            "rejected"
                if matches!(
                    reply.reason.as_str(),
                    "no_begin" | "incomplete" | "hash_mismatch"
                ) =>
            {
                return AttemptOutcome::ChunkError;
            }
            "rejected" if is_transient(&reply.reason) => return AttemptOutcome::Pending,
            "failed" | "rejected" => OtaDeliveryState::Failed,
            _ => return AttemptOutcome::Pending,
        };
        let (active_version, active_sha256) = active_fields(&reply);
        let detail = if reply.detail.is_empty() {
            reply.reason
        } else {
            reply.detail
        };
        AttemptOutcome::Terminal {
            state,
            detail,
            active_version,
            active_sha256,
        }
    }

    async fn send_chunks(
        &self,
        transport: &impl OtaTransport,
        row: &OtaDeliveryRow,
        bytes: &[u8],
    ) -> ChunkOutcome {
        let total = bytes.len();
        let mut offset = 0usize;
        while offset < total {
            let end = offset.saturating_add(self.chunk_size).min(total);
            let Some(slice) = bytes.get(offset..end) else {
                return ChunkOutcome::Pending;
            };
            let chunk = json!({
                "schema": OTA_SCHEMA,
                "op": "chunk",
                "device_id": row.device_id.as_str(),
                "sha256": row.sha256.as_str(),
                "offset": offset,
                "data": BASE64_STANDARD.encode(slice),
            });
            let result = transport
                .query(DEVICE_KEY, chunk.to_string().as_bytes())
                .await;
            let Some(reply) = parse_reply(&result) else {
                return ChunkOutcome::Pending;
            };
            match reply.outcome.as_str() {
                "chunk_ok" => {
                    let expected = u64::try_from(end).unwrap_or(u64::MAX);
                    if reply.received != Some(expected) {
                        return ChunkOutcome::Restart;
                    }
                }
                "rejected" => return ChunkOutcome::Restart,
                _ => return ChunkOutcome::Pending,
            }
            offset = end;
        }
        ChunkOutcome::Complete
    }

    fn pending(&mut self, row: &OtaDeliveryRow, now: Instant) -> DeliveryAttempt {
        let retry_in = self.delivery_backoff.current();
        let should_log = self
            .last_delivery_log
            .is_none_or(|last| now.saturating_duration_since(last) >= PENDING_LOG_INTERVAL);
        if should_log {
            (self.log)(&format!(
                "OTA delivery pending device={} version={}; retrying in {} ms",
                row.device_id,
                row.version,
                retry_in.as_millis()
            ));
            self.last_delivery_log = Some(now);
        }
        self.delivery_backoff.advance();
        DeliveryAttempt::Pending { retry_in }
    }

    /// Reports the oldest terminal delivery whose `reported_at_ms` is NULL by
    /// sending `op:"delivery_ack"` on `bench/gateway/ota`.
    ///
    /// Only `{"schema":1,"outcome":"accepted"}` sets `reported_at_ms`; any
    /// timeout, error, or other reply keeps the row unreported and returns
    /// [`ReportAttempt::Pending`] with the next backoff delay.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when reading or updating the store fails.
    pub(crate) async fn report_next(
        &mut self,
        transport: &impl OtaTransport,
        now: Instant,
    ) -> Result<ReportAttempt, StoreError> {
        let row = {
            let store = self.store.lock().await;
            store.unreported_ota_deliveries().await?.into_iter().next()
        };
        let Some(row) = row else {
            return Ok(ReportAttempt::Idle);
        };
        let package = {
            let store = self.store.lock().await;
            store.ota_package(&row.sha256).await?
        };
        let (kind, target) = match &package {
            Some(package) => (package.meta.kind.clone(), package.meta.target.clone()),
            None => ("pi-os".to_string(), "pi-gateway".to_string()),
        };
        let ack = json!({
            "schema": OTA_SCHEMA,
            "op": "delivery_ack",
            "device_id": row.device_id.as_str(),
            "kind": kind,
            "target": target,
            "version": row.version,
            "sha256": row.sha256.as_str(),
            "outcome": row.state.as_str(),
            "active_version": row.active_version.unwrap_or(0),
            "active_sha256": row.active_sha256,
            "detail": row.detail.as_str(),
        });
        let result = transport.query(FLEET_KEY, ack.to_string().as_bytes()).await;
        let accepted = parse_reply(&result).is_some_and(|reply| reply.outcome == "accepted");
        if accepted {
            {
                let mut store = self.store.lock().await;
                store
                    .mark_ota_delivery_reported(row.id, now_unix_ms())
                    .await?;
            }
            (self.log)(&format!(
                "OTA report accepted device={} version={}",
                row.device_id, row.version
            ));
            self.report_backoff.reset();
            self.last_report_log = None;
            Ok(ReportAttempt::Reported)
        } else {
            let retry_in = self.report_backoff.current();
            let should_log = self
                .last_report_log
                .is_none_or(|last| now.saturating_duration_since(last) >= PENDING_LOG_INTERVAL);
            if should_log {
                (self.log)(&format!(
                    "OTA report pending device={} version={}",
                    row.device_id, row.version
                ));
                self.last_report_log = Some(now);
            }
            self.report_backoff.advance();
            Ok(ReportAttempt::Pending { retry_in })
        }
    }
}

/// Device `reason`s that say nothing about the package: another update is in
/// progress, or the device had a storage problem. The delivery stays pending.
fn is_transient(reason: &str) -> bool {
    matches!(
        reason,
        "busy" | "io_error" | "state_error" | "install_failed"
    )
}

/// Runs the delivery task until the process exits.
///
/// Wakes on [`OtaState::notify`] (a new pending delivery) and on startup, then
/// drains pending deliveries oldest-first and unreported terminal rows,
/// sleeping until the earliest retry deadline when either side has to back
/// off. Does nothing while OTA is disabled.
pub(crate) async fn run_delivery_task(
    transport: &impl OtaTransport,
    store: SharedStore,
    ota: Arc<OtaState>,
    log: Logger,
    wake: Arc<Notify>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if !ota.enabled() {
        return std::future::pending().await;
    }
    let mut task = DeliveryTask::new(store, log, ota.chunk_size());
    let mut retry_at: Option<Instant> = None;
    loop {
        if retry_at.is_none_or(|at| Instant::now() >= at) {
            let now = Instant::now();
            let mut next_retry: Option<Duration> = None;
            let mut waiting = BTreeSet::new();
            loop {
                match task.deliver_next(transport, now, &mut waiting).await? {
                    DeliveryAttempt::Terminal => {}
                    DeliveryAttempt::Idle => break,
                    DeliveryAttempt::Pending { retry_in } => next_retry = Some(retry_in),
                }
            }
            loop {
                match task.report_next(transport, now).await? {
                    ReportAttempt::Reported => {}
                    ReportAttempt::Idle => break,
                    ReportAttempt::Pending { retry_in } => {
                        next_retry =
                            Some(next_retry.map_or(retry_in, |current| current.min(retry_in)));
                        break;
                    }
                }
            }
            retry_at = next_retry.map(|delay| Instant::now() + delay);
        }
        tokio::select! {
            _ = wake.notified() => {
                retry_at = None;
            }
            () = crate::wait_until(retry_at) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{OtaDeliveryUpdate, OtaPackageOutcome, OtaPackageUpload, Store, StoreCaps};
    use std::collections::VecDeque;
    use std::sync::Mutex as StdMutex;
    use tokio::sync::Mutex;

    const DEVICE: &str = "pi-gateway-01";
    const OTHER_DEVICE: &str = "pi-gateway-02";

    fn trust_store() -> TrustStore {
        TrustStore::from_json_bytes(include_bytes!(
            "../../../bench/fixtures/ota/test-trusted-keys.json"
        ))
        .unwrap()
    }

    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(format!("../../bench/fixtures/ota/{name}")).unwrap()
    }

    fn log_capture() -> (Logger, Arc<StdMutex<Vec<String>>>) {
        let lines = Arc::new(StdMutex::new(Vec::new()));
        let value = lines.clone();
        (
            Arc::new(move |line| value.lock().unwrap().push(line.to_string())),
            lines,
        )
    }

    fn shared_store(store: Store) -> SharedStore {
        Arc::new(Mutex::new(store))
    }

    async fn open_store(path: &Path) -> Store {
        let (log, _lines) = log_capture();
        Store::open(path, StoreCaps::default(), log).await.unwrap()
    }

    async fn cache_fixture(store: &mut Store, name: &str, stored_at_ms: i64) -> VerifiedPackage {
        let bytes = fixture(name);
        let verified = verify_package(&bytes, DEFAULT_OTA_MAX_BYTES, &trust_store()).unwrap();
        let outcome = store
            .store_ota_package(
                &OtaPackageUpload {
                    sha256: &verified.sha256,
                    kind: &verified.kind,
                    target: &verified.target,
                    version: verified.version,
                    label: &verified.label,
                    package: &bytes,
                    stored_at_ms,
                },
                DEFAULT_OTA_MAX_BYTES,
            )
            .await
            .unwrap();
        assert!(matches!(outcome, OtaPackageOutcome::Stored { .. }));
        verified
    }

    type RecordedQuery = (String, Vec<u8>);

    struct FakeTransport {
        results: StdMutex<VecDeque<QueryResult>>,
        queries: StdMutex<Vec<RecordedQuery>>,
    }

    impl FakeTransport {
        fn new(results: Vec<QueryResult>) -> Self {
            Self {
                results: StdMutex::new(VecDeque::from(results)),
                queries: StdMutex::new(Vec::new()),
            }
        }

        fn queries(&self) -> Vec<RecordedQuery> {
            self.queries.lock().unwrap().clone()
        }

        fn json_queries(&self) -> Vec<(String, serde_json::Value)> {
            self.queries()
                .into_iter()
                .map(|(key, payload)| {
                    (
                        key,
                        serde_json::from_slice::<serde_json::Value>(&payload).unwrap(),
                    )
                })
                .collect()
        }
    }

    impl OtaTransport for FakeTransport {
        fn query<'a>(&'a self, key: &'a str, payload: &'a [u8]) -> BoxFuture<'a, QueryResult> {
            Box::pin(async move {
                self.queries
                    .lock()
                    .unwrap()
                    .push((key.to_string(), payload.to_vec()));
                self.results
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or(QueryResult::Failed)
            })
        }
    }

    fn reply(value: serde_json::Value) -> QueryResult {
        QueryResult::Replies(vec![TransportReply::Payload(
            serde_json::to_vec(&value).unwrap(),
        )])
    }

    fn no_reply() -> QueryResult {
        QueryResult::Replies(vec![])
    }

    fn begin_ready(version: u32) -> QueryResult {
        reply(json!({
            "schema": 1,
            "outcome": "ready",
            "reason": "",
            "detail": "",
            "version": version,
            "active_version": 0,
            "active_sha256": null,
        }))
    }

    fn chunk_ok(received: u64) -> QueryResult {
        reply(json!({
            "schema": 1,
            "outcome": "chunk_ok",
            "received": received,
        }))
    }

    fn commit_reply(
        outcome: &str,
        reason: &str,
        detail: &str,
        active_version: u32,
        active_sha256: Option<&str>,
    ) -> QueryResult {
        reply(json!({
            "schema": 1,
            "outcome": outcome,
            "reason": reason,
            "detail": detail,
            "version": 1,
            "active_version": active_version,
            "active_sha256": active_sha256,
        }))
    }

    fn chunk_count(total: usize, chunk_size: usize) -> usize {
        total.div_ceil(chunk_size)
    }

    fn chunk_results(total: usize, chunk_size: usize) -> Vec<QueryResult> {
        let mut results = Vec::new();
        let mut offset = 0usize;
        while offset < total {
            let end = (offset + chunk_size).min(total);
            results.push(chunk_ok(end as u64));
            offset = end;
        }
        results
    }

    #[test]
    fn load_trust_store_reads_fixture_and_rejects_missing_or_invalid() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.json");
        let error = load_trust_store(&missing).unwrap_err();
        assert!(error.contains("failed to read OTA trusted keys"), "{error}");

        let invalid = dir.path().join("invalid.json");
        std::fs::write(&invalid, b"not json").unwrap();
        let error = load_trust_store(&invalid).unwrap_err();
        assert!(error.contains("invalid OTA trusted keys"), "{error}");

        let valid = dir.path().join("keys.json");
        std::fs::write(
            &valid,
            include_bytes!("../../../bench/fixtures/ota/test-trusted-keys.json"),
        )
        .unwrap();
        let store = load_trust_store(&valid).unwrap();
        assert_eq!(store.len(), 3);
    }

    #[test]
    fn verify_package_accepts_fixtures_and_rejects_tampered_and_oversize() {
        let trust = trust_store();
        let bytes = fixture("pi-os-v1.nixyota");
        let verified = verify_package(&bytes, DEFAULT_OTA_MAX_BYTES, &trust).unwrap();
        assert_eq!(verified.sha256, sha256_hex(&bytes));
        assert_eq!(verified.sha256.len(), 64);
        assert_eq!(verified.kind, "pi-os");
        assert_eq!(verified.target, "pi-gateway");
        assert_eq!(verified.version, 1);
        assert_eq!(verified.size, bytes.len() as u64);
        assert!(!verified.label.is_empty());

        let mcu = fixture("mcu-v1.nixyota");
        let verified = verify_package(&mcu, DEFAULT_OTA_MAX_BYTES, &trust).unwrap();
        assert_eq!(verified.kind, "stm32-node");
        assert_eq!(verified.target, "stm32f103rb");

        let tampered = fixture("pi-os-v2-tampered.nixyota");
        assert!(matches!(
            verify_package(&tampered, DEFAULT_OTA_MAX_BYTES, &trust),
            Err(PackageUploadError::Invalid(_))
        ));
        assert!(matches!(
            verify_package(b"not a package", DEFAULT_OTA_MAX_BYTES, &trust),
            Err(PackageUploadError::Invalid(_))
        ));
        assert!(matches!(
            verify_package(&bytes, bytes.len() - 1, &trust),
            Err(PackageUploadError::TooLarge(_))
        ));
    }

    #[tokio::test]
    async fn delivery_begin_chunks_commit_installs_and_logs() {
        let dir = tempfile::tempdir().unwrap();
        let (log, lines) = log_capture();
        let mut store = open_store(&dir.path().join("phone.db")).await;
        let package = cache_fixture(&mut store, "pi-os-v1.nixyota", 100).await;
        let bytes = fixture("pi-os-v1.nixyota");
        let chunk_size = 512;
        let chunks = chunk_count(bytes.len(), chunk_size);
        assert!(chunks > 1, "fixture should need multiple chunks");
        let (row, created) = store
            .insert_ota_delivery(DEVICE, &package.sha256, 1, 1_000)
            .await
            .unwrap();
        assert!(created);
        let shared = shared_store(store);

        let mut results = vec![begin_ready(1)];
        results.extend(chunk_results(bytes.len(), chunk_size));
        results.push(commit_reply(
            "installed",
            "",
            "health check passed",
            1,
            Some(&package.sha256),
        ));
        let transport = FakeTransport::new(results);
        let mut task = DeliveryTask::new(Arc::clone(&shared), log.clone(), chunk_size);

        assert_eq!(
            task.deliver_next(&transport, Instant::now(), &mut BTreeSet::new())
                .await
                .unwrap(),
            DeliveryAttempt::Terminal
        );
        let stored = shared.lock().await.ota_deliveries().await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].id, row.id);
        assert_eq!(stored[0].state, OtaDeliveryState::Installed);
        assert_eq!(stored[0].detail, "health check passed");
        assert_eq!(stored[0].active_version, Some(1));
        assert_eq!(
            stored[0].active_sha256.as_deref(),
            Some(package.sha256.as_str())
        );
        assert_eq!(stored[0].reported_at_ms, None);

        let queries = transport.json_queries();
        assert_eq!(queries.len(), 1 + chunks + 1);
        assert!(queries.iter().all(|(key, _)| key == DEVICE_KEY));
        assert_eq!(queries[0].1["op"], "begin");
        assert_eq!(queries[0].1["schema"], 1);
        assert_eq!(queries[0].1["device_id"], DEVICE);
        assert_eq!(queries[0].1["sha256"], package.sha256.as_str());
        assert_eq!(queries[0].1["kind"], "pi-os");
        assert_eq!(queries[0].1["target"], "pi-gateway");
        assert_eq!(queries[0].1["version"], 1);
        assert_eq!(queries[0].1["label"], package.label.as_str());
        assert_eq!(queries[0].1["size"], bytes.len() as u64);

        let mut reassembled = Vec::new();
        let mut expected_offset = 0usize;
        for (index, (_, query)) in queries[1..=chunks].iter().enumerate() {
            assert_eq!(query["op"], "chunk");
            assert_eq!(query["device_id"], DEVICE);
            assert_eq!(query["offset"], expected_offset as u64);
            let data = BASE64_STANDARD
                .decode(query["data"].as_str().unwrap())
                .unwrap();
            assert!(data.len() <= chunk_size);
            reassembled.extend_from_slice(&data);
            expected_offset += data.len();
            assert!(index < chunks);
        }
        assert_eq!(reassembled, bytes);
        let last = &queries[chunks + 1].1;
        assert_eq!(last["op"], "commit");
        assert_eq!(last["device_id"], DEVICE);
        assert_eq!(last["sha256"], package.sha256.as_str());

        let lines = lines.lock().unwrap().clone();
        assert!(lines.iter().any(|line| {
            line == "OTA delivery device=pi-gateway-01 version=1 outcome=installed"
        }));
        assert!(!lines.iter().any(|line| line.contains("pending")));
    }

    #[tokio::test]
    async fn delivery_begin_have_marks_installed_and_rejected_marks_failed() {
        let dir = tempfile::tempdir().unwrap();
        let (log, lines) = log_capture();
        let mut store = open_store(&dir.path().join("phone.db")).await;
        let package = cache_fixture(&mut store, "pi-os-v1.nixyota", 100).await;
        store
            .insert_ota_delivery(DEVICE, &package.sha256, 1, 1_000)
            .await
            .unwrap();
        let shared = shared_store(store);
        let mut task = DeliveryTask::new(Arc::clone(&shared), log.clone(), DEFAULT_OTA_CHUNK_SIZE);

        let transport = FakeTransport::new(vec![reply(json!({
            "schema": 1,
            "outcome": "have",
            "reason": "",
            "detail": "",
            "version": 1,
            "active_version": 1,
            "active_sha256": package.sha256,
        }))]);
        assert_eq!(
            task.deliver_next(&transport, Instant::now(), &mut BTreeSet::new())
                .await
                .unwrap(),
            DeliveryAttempt::Terminal
        );
        assert_eq!(transport.queries().len(), 1);
        let rows = shared.lock().await.ota_deliveries().await.unwrap();
        assert_eq!(rows[0].state, OtaDeliveryState::Installed);
        assert_eq!(rows[0].active_version, Some(1));
        assert_eq!(
            rows[0].active_sha256.as_deref(),
            Some(package.sha256.as_str())
        );
        assert!(lines.lock().unwrap().iter().any(|line| {
            line == "OTA delivery device=pi-gateway-01 version=1 outcome=installed"
        }));

        // A rejected begin marks the delivery failed with detail = reason.
        let dir = tempfile::tempdir().unwrap();
        let (log, lines) = log_capture();
        let mut store = open_store(&dir.path().join("phone.db")).await;
        let package = cache_fixture(&mut store, "pi-os-v1.nixyota", 100).await;
        store
            .insert_ota_delivery(DEVICE, &package.sha256, 1, 1_000)
            .await
            .unwrap();
        let shared = shared_store(store);
        let mut task = DeliveryTask::new(Arc::clone(&shared), log.clone(), DEFAULT_OTA_CHUNK_SIZE);
        let transport = FakeTransport::new(vec![reply(json!({
            "schema": 1,
            "outcome": "rejected",
            "reason": "downgrade",
            "detail": "version 1 is below the device floor",
            "version": 1,
            "active_version": 5,
            "active_sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        }))]);
        assert_eq!(
            task.deliver_next(&transport, Instant::now(), &mut BTreeSet::new())
                .await
                .unwrap(),
            DeliveryAttempt::Terminal
        );
        assert_eq!(transport.queries().len(), 1);
        let rows = shared.lock().await.ota_deliveries().await.unwrap();
        assert_eq!(rows[0].state, OtaDeliveryState::Failed);
        assert_eq!(rows[0].detail, "downgrade");
        assert_eq!(rows[0].active_version, Some(5));
        assert!(
            lines.lock().unwrap().iter().any(|line| {
                line == "OTA delivery device=pi-gateway-01 version=1 outcome=failed"
            })
        );
    }

    #[tokio::test]
    async fn delivery_commit_timeout_leaves_pending_until_commit_reply() {
        let dir = tempfile::tempdir().unwrap();
        let (log, lines) = log_capture();
        let mut store = open_store(&dir.path().join("phone.db")).await;
        let package = cache_fixture(&mut store, "pi-os-v1.nixyota", 100).await;
        let bytes = fixture("pi-os-v1.nixyota");
        let chunk_size = 4096;
        store
            .insert_ota_delivery(DEVICE, &package.sha256, 1, 1_000)
            .await
            .unwrap();
        let shared = shared_store(store);
        let mut task = DeliveryTask::new(Arc::clone(&shared), log.clone(), chunk_size);

        // begin ready, chunks ok, then the commit query gets no reply: the
        // delivery must stay pending (ack-after-commit).
        let mut first = vec![begin_ready(1)];
        first.extend(chunk_results(bytes.len(), chunk_size));
        first.push(no_reply());
        let transport = FakeTransport::new(first);
        let t0 = Instant::now();
        assert_eq!(
            task.deliver_next(&transport, t0, &mut BTreeSet::new())
                .await
                .unwrap(),
            DeliveryAttempt::Pending {
                retry_in: Duration::from_millis(500)
            }
        );
        let rows = shared.lock().await.ota_deliveries().await.unwrap();
        assert_eq!(rows[0].state, OtaDeliveryState::Pending);
        assert_eq!(rows[0].active_version, None);
        assert_eq!(rows[0].active_sha256, None);
        assert_eq!(rows[0].detail, "");
        let queries = transport.json_queries();
        assert_eq!(queries.last().unwrap().1["op"], "commit");
        let pending_logs: Vec<_> = lines
            .lock()
            .unwrap()
            .iter()
            .filter(|line| line.contains("OTA delivery pending"))
            .cloned()
            .collect();
        assert_eq!(
            pending_logs,
            vec!["OTA delivery pending device=pi-gateway-01 version=1; retrying in 500 ms"]
        );

        // A malformed commit reply also leaves the row pending; the second
        // attempt inside the one-second throttle window logs nothing.
        let mut second = vec![begin_ready(1)];
        second.extend(chunk_results(bytes.len(), chunk_size));
        second.push(reply(json!({"schema": 1, "outcome": "bogus"})));
        let transport = FakeTransport::new(second);
        assert_eq!(
            task.deliver_next(
                &transport,
                t0 + Duration::from_millis(300),
                &mut BTreeSet::new()
            )
            .await
            .unwrap(),
            DeliveryAttempt::Pending {
                retry_in: Duration::from_secs(1)
            }
        );
        assert_eq!(
            shared.lock().await.ota_deliveries().await.unwrap()[0].state,
            OtaDeliveryState::Pending
        );
        assert_eq!(
            lines
                .lock()
                .unwrap()
                .iter()
                .filter(|line| line.contains("OTA delivery pending"))
                .count(),
            1
        );

        // Once the Pi replies with the commit outcome, the row becomes
        // terminal with the reply's active snapshot.
        let mut third = vec![begin_ready(1)];
        third.extend(chunk_results(bytes.len(), chunk_size));
        third.push(commit_reply(
            "installed",
            "",
            "health check passed",
            1,
            Some(&package.sha256),
        ));
        let transport = FakeTransport::new(third);
        assert_eq!(
            task.deliver_next(
                &transport,
                t0 + Duration::from_secs(2),
                &mut BTreeSet::new()
            )
            .await
            .unwrap(),
            DeliveryAttempt::Terminal
        );
        let rows = shared.lock().await.ota_deliveries().await.unwrap();
        assert_eq!(rows[0].state, OtaDeliveryState::Installed);
        assert_eq!(rows[0].active_version, Some(1));
        assert_eq!(rows[0].detail, "health check passed");
    }

    #[tokio::test]
    async fn delivery_commit_rolled_back_and_rejected_replies_are_terminal() {
        let dir = tempfile::tempdir().unwrap();
        let (log, _lines) = log_capture();
        let mut store = open_store(&dir.path().join("phone.db")).await;
        let package = cache_fixture(&mut store, "pi-os-v4-bad-health.nixyota", 100).await;
        let bytes = fixture("pi-os-v4-bad-health.nixyota");
        let chunk_size = 4096;
        store
            .insert_ota_delivery(DEVICE, &package.sha256, 4, 1_000)
            .await
            .unwrap();
        let shared = shared_store(store);
        let mut task = DeliveryTask::new(Arc::clone(&shared), log.clone(), chunk_size);

        let active_sha = "b".repeat(64);
        let mut results = vec![begin_ready(4)];
        results.extend(chunk_results(bytes.len(), chunk_size));
        results.push(commit_reply(
            "rolled_back",
            "health_check_failed",
            "health check exited 1",
            1,
            Some(&active_sha),
        ));
        let transport = FakeTransport::new(results);
        assert_eq!(
            task.deliver_next(&transport, Instant::now(), &mut BTreeSet::new())
                .await
                .unwrap(),
            DeliveryAttempt::Terminal
        );
        let rows = shared.lock().await.ota_deliveries().await.unwrap();
        assert_eq!(rows[0].state, OtaDeliveryState::RolledBack);
        assert_eq!(rows[0].detail, "health check exited 1");
        assert_eq!(rows[0].active_version, Some(1));
        assert_eq!(rows[0].active_sha256.as_deref(), Some(active_sha.as_str()));

        // A `rejected` commit reply maps to failed.
        let dir = tempfile::tempdir().unwrap();
        let (log, _lines) = log_capture();
        let mut store = open_store(&dir.path().join("phone.db")).await;
        let package = cache_fixture(&mut store, "pi-os-v1.nixyota", 100).await;
        let bytes = fixture("pi-os-v1.nixyota");
        store
            .insert_ota_delivery(DEVICE, &package.sha256, 1, 1_000)
            .await
            .unwrap();
        let shared = shared_store(store);
        let mut task = DeliveryTask::new(Arc::clone(&shared), log.clone(), chunk_size);
        let mut results = vec![begin_ready(1)];
        results.extend(chunk_results(bytes.len(), chunk_size));
        results.push(commit_reply(
            "rejected",
            "version_conflict",
            "same version with different sha256",
            0,
            None,
        ));
        let transport = FakeTransport::new(results);
        assert_eq!(
            task.deliver_next(&transport, Instant::now(), &mut BTreeSet::new())
                .await
                .unwrap(),
            DeliveryAttempt::Terminal
        );
        let rows = shared.lock().await.ota_deliveries().await.unwrap();
        assert_eq!(rows[0].state, OtaDeliveryState::Failed);
        assert_eq!(rows[0].detail, "same version with different sha256");
        assert_eq!(rows[0].active_version, None);
        assert_eq!(rows[0].active_sha256, None);
    }

    #[tokio::test]
    async fn delivery_chunk_error_restarts_from_begin() {
        let dir = tempfile::tempdir().unwrap();
        let (log, lines) = log_capture();
        let mut store = open_store(&dir.path().join("phone.db")).await;
        let package = cache_fixture(&mut store, "pi-os-v1.nixyota", 100).await;
        let bytes = fixture("pi-os-v1.nixyota");
        let chunk_size = 512;
        let chunks = chunk_count(bytes.len(), chunk_size);
        store
            .insert_ota_delivery(DEVICE, &package.sha256, 1, 1_000)
            .await
            .unwrap();
        let shared = shared_store(store);
        let mut task = DeliveryTask::new(Arc::clone(&shared), log.clone(), chunk_size);

        // First chunk attempt is rejected: the task must restart with begin.
        let mut results = vec![
            begin_ready(1),
            reply(json!({
                "schema": 1,
                "outcome": "rejected",
                "reason": "chunk_offset",
                "detail": "expected offset 0",
            })),
            begin_ready(1),
        ];
        results.extend(chunk_results(bytes.len(), chunk_size));
        results.push(commit_reply(
            "installed",
            "",
            "health check passed",
            1,
            Some(&package.sha256),
        ));
        let transport = FakeTransport::new(results);
        assert_eq!(
            task.deliver_next(&transport, Instant::now(), &mut BTreeSet::new())
                .await
                .unwrap(),
            DeliveryAttempt::Terminal
        );
        let queries = transport.json_queries();
        assert_eq!(queries.len(), 2 + 1 + chunks + 1);
        assert_eq!(queries[0].1["op"], "begin");
        assert_eq!(queries[1].1["op"], "chunk");
        assert_eq!(queries[2].1["op"], "begin");
        assert_eq!(queries[3].1["op"], "chunk");
        assert_eq!(queries.last().unwrap().1["op"], "commit");
        let rows = shared.lock().await.ota_deliveries().await.unwrap();
        assert_eq!(rows[0].state, OtaDeliveryState::Installed);
        assert!(lines.lock().unwrap().iter().any(|line| {
            line == "OTA delivery device=pi-gateway-01 version=1 outcome=installed"
        }));

        // A wrong `received` count is also a chunk error; persistent chunk
        // errors fall back to pending with backoff after the restart cap.
        let dir = tempfile::tempdir().unwrap();
        let (log, _lines) = log_capture();
        let mut store = open_store(&dir.path().join("phone.db")).await;
        let package = cache_fixture(&mut store, "pi-os-v1.nixyota", 100).await;
        store
            .insert_ota_delivery(DEVICE, &package.sha256, 1, 1_000)
            .await
            .unwrap();
        let shared = shared_store(store);
        let mut task = DeliveryTask::new(Arc::clone(&shared), log.clone(), chunk_size);
        let mut results = Vec::new();
        for _ in 0..=MAX_CHUNK_RESTARTS {
            results.push(begin_ready(1));
            results.push(chunk_ok(1));
        }
        let transport = FakeTransport::new(results);
        assert_eq!(
            task.deliver_next(&transport, Instant::now(), &mut BTreeSet::new())
                .await
                .unwrap(),
            DeliveryAttempt::Pending {
                retry_in: Duration::from_millis(500)
            }
        );
        assert_eq!(
            transport
                .json_queries()
                .iter()
                .filter(|(_, query)| query["op"] == "begin")
                .count(),
            MAX_CHUNK_RESTARTS + 1
        );
        assert_eq!(
            shared.lock().await.ota_deliveries().await.unwrap()[0].state,
            OtaDeliveryState::Pending
        );
    }

    #[tokio::test]
    async fn delivery_processes_pending_oldest_first_and_ignores_terminal_rows() {
        let dir = tempfile::tempdir().unwrap();
        let (log, _lines) = log_capture();
        let mut store = open_store(&dir.path().join("phone.db")).await;
        let first = cache_fixture(&mut store, "pi-os-v1.nixyota", 100).await;
        let second = cache_fixture(&mut store, "pi-os-v2.nixyota", 200).await;
        store
            .insert_ota_delivery(DEVICE, &first.sha256, 1, 1_000)
            .await
            .unwrap();
        store
            .insert_ota_delivery(OTHER_DEVICE, &second.sha256, 2, 1_001)
            .await
            .unwrap();
        let shared = shared_store(store);
        let mut task = DeliveryTask::new(Arc::clone(&shared), log.clone(), DEFAULT_OTA_CHUNK_SIZE);

        // First call handles the older DEVICE row via `have`.
        let transport = FakeTransport::new(vec![reply(json!({
            "schema": 1,
            "outcome": "have",
            "reason": "",
            "detail": "",
            "version": 1,
            "active_version": 1,
            "active_sha256": first.sha256,
        }))]);
        assert_eq!(
            task.deliver_next(&transport, Instant::now(), &mut BTreeSet::new())
                .await
                .unwrap(),
            DeliveryAttempt::Terminal
        );
        let queries = transport.json_queries();
        assert_eq!(queries[0].1["device_id"], DEVICE);

        // Second call handles the next oldest pending row.
        let transport = FakeTransport::new(vec![reply(json!({
            "schema": 1,
            "outcome": "have",
            "reason": "",
            "detail": "",
            "version": 2,
            "active_version": 2,
            "active_sha256": second.sha256,
        }))]);
        assert_eq!(
            task.deliver_next(&transport, Instant::now(), &mut BTreeSet::new())
                .await
                .unwrap(),
            DeliveryAttempt::Terminal
        );
        let queries = transport.json_queries();
        assert_eq!(queries[0].1["device_id"], OTHER_DEVICE);
        assert_eq!(
            task.deliver_next(&transport, Instant::now(), &mut BTreeSet::new())
                .await
                .unwrap(),
            DeliveryAttempt::Idle
        );
    }

    #[tokio::test]
    async fn report_sends_delivery_ack_retries_until_accepted_and_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("phone.db");
        let (log, lines) = log_capture();
        let package;
        {
            let mut store = open_store(&path).await;
            package = cache_fixture(&mut store, "pi-os-v1.nixyota", 100).await;
            let (row, _) = store
                .insert_ota_delivery(DEVICE, &package.sha256, 1, 1_000)
                .await
                .unwrap();
            store
                .finish_ota_delivery(
                    row.id,
                    &OtaDeliveryUpdate {
                        state: OtaDeliveryState::Installed,
                        detail: "health check passed",
                        active_version: Some(1),
                        active_sha256: Some(&package.sha256),
                        updated_at_ms: 2_000,
                    },
                )
                .await
                .unwrap();
        }

        // Reopen the store (phone restart) and retry the unreported row: the
        // first report gets no reply and stays unreported.
        let shared = shared_store(open_store(&path).await);
        let mut task = DeliveryTask::new(Arc::clone(&shared), log.clone(), DEFAULT_OTA_CHUNK_SIZE);
        let transport = FakeTransport::new(vec![no_reply()]);
        let t0 = Instant::now();
        assert_eq!(
            task.report_next(&transport, t0).await.unwrap(),
            ReportAttempt::Pending {
                retry_in: Duration::from_millis(500)
            }
        );
        assert_eq!(
            shared
                .lock()
                .await
                .unreported_ota_deliveries()
                .await
                .unwrap()
                .len(),
            1
        );
        let queries = transport.json_queries();
        assert_eq!(queries.len(), 1);
        assert_eq!(queries[0].0, FLEET_KEY);
        let ack = &queries[0].1;
        assert_eq!(ack["schema"], 1);
        assert_eq!(ack["op"], "delivery_ack");
        assert_eq!(ack["device_id"], DEVICE);
        assert_eq!(ack["kind"], "pi-os");
        assert_eq!(ack["target"], "pi-gateway");
        assert_eq!(ack["version"], 1);
        assert_eq!(ack["sha256"], package.sha256.as_str());
        assert_eq!(ack["outcome"], "installed");
        assert_eq!(ack["active_version"], 1);
        assert_eq!(ack["active_sha256"], package.sha256.as_str());
        assert_eq!(ack["detail"], "health check passed");
        assert!(
            lines
                .lock()
                .unwrap()
                .iter()
                .any(|line| line == "OTA report pending device=pi-gateway-01 version=1")
        );

        // An error reply also stays unreported; the retry is throttled and
        // backs off to 1 s.
        let transport = FakeTransport::new(vec![reply(json!({
            "schema": 1,
            "outcome": "error",
            "detail": "storage unavailable",
        }))]);
        assert_eq!(
            task.report_next(&transport, t0 + Duration::from_millis(300))
                .await
                .unwrap(),
            ReportAttempt::Pending {
                retry_in: Duration::from_secs(1)
            }
        );
        assert_eq!(
            lines
                .lock()
                .unwrap()
                .iter()
                .filter(|line| line == &"OTA report pending device=pi-gateway-01 version=1")
                .count(),
            1
        );

        // Only {"outcome":"accepted"} marks the row reported.
        let transport = FakeTransport::new(vec![reply(json!({
            "schema": 1,
            "outcome": "accepted",
        }))]);
        assert_eq!(
            task.report_next(&transport, t0 + Duration::from_secs(2))
                .await
                .unwrap(),
            ReportAttempt::Reported
        );
        let rows = shared.lock().await.ota_deliveries().await.unwrap();
        assert!(rows[0].reported_at_ms.is_some());
        assert!(
            shared
                .lock()
                .await
                .unreported_ota_deliveries()
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            task.report_next(&transport, t0 + Duration::from_secs(3))
                .await
                .unwrap(),
            ReportAttempt::Idle
        );
        assert!(
            lines
                .lock()
                .unwrap()
                .iter()
                .any(|line| line == "OTA report accepted device=pi-gateway-01 version=1")
        );
    }

    #[tokio::test]
    async fn report_skips_pending_rows_and_reports_terminal_rows_only() {
        let dir = tempfile::tempdir().unwrap();
        let (log, _lines) = log_capture();
        let mut store = open_store(&dir.path().join("phone.db")).await;
        let package = cache_fixture(&mut store, "pi-os-v1.nixyota", 100).await;
        store
            .insert_ota_delivery(DEVICE, &package.sha256, 1, 1_000)
            .await
            .unwrap();
        let shared = shared_store(store);
        let mut task = DeliveryTask::new(Arc::clone(&shared), log.clone(), DEFAULT_OTA_CHUNK_SIZE);
        let transport = FakeTransport::new(vec![]);
        assert_eq!(
            task.report_next(&transport, Instant::now()).await.unwrap(),
            ReportAttempt::Idle
        );
        assert!(transport.queries().is_empty());
    }

    #[tokio::test]
    async fn run_delivery_task_drains_on_startup_and_wakes_on_notify() {
        let dir = tempfile::tempdir().unwrap();
        let (log, _lines) = log_capture();
        let mut store = open_store(&dir.path().join("phone.db")).await;
        let first = cache_fixture(&mut store, "pi-os-v1.nixyota", 100).await;
        let second = cache_fixture(&mut store, "pi-os-v2.nixyota", 200).await;
        store
            .insert_ota_delivery(DEVICE, &first.sha256, 1, 1_000)
            .await
            .unwrap();
        let shared = shared_store(store);
        let ota = Arc::new(OtaState::new(
            Some(trust_store()),
            1_000_000,
            DEFAULT_OTA_CHUNK_SIZE,
        ));
        let wake = ota.wake();
        let transport = Arc::new(FakeTransport::new(vec![
            reply(json!({
                "schema": 1,
                "outcome": "have",
                "reason": "",
                "detail": "",
                "version": 1,
                "active_version": 1,
                "active_sha256": first.sha256,
            })),
            reply(json!({"schema": 1, "outcome": "accepted"})),
            reply(json!({
                "schema": 1,
                "outcome": "have",
                "reason": "",
                "detail": "",
                "version": 2,
                "active_version": 2,
                "active_sha256": second.sha256,
            })),
            reply(json!({"schema": 1, "outcome": "accepted"})),
        ]));
        let task_transport = Arc::clone(&transport);
        let task_ota = Arc::clone(&ota);
        let task_shared = Arc::clone(&shared);
        let handle = tokio::spawn(async move {
            let _ =
                run_delivery_task(task_transport.as_ref(), task_shared, task_ota, log, wake).await;
        });

        // The startup pass delivers and reports the pending row without a wake.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let rows = shared.lock().await.ota_deliveries().await.unwrap();
            if rows.iter().all(|row| row.reported_at_ms.is_some()) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "startup delivery was not reported"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // A newly queued delivery wakes the idle task.
        {
            let mut store = shared.lock().await;
            store
                .insert_ota_delivery(OTHER_DEVICE, &second.sha256, 2, 2_000)
                .await
                .unwrap();
        }
        ota.notify();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let rows = shared.lock().await.ota_deliveries().await.unwrap();
            if rows.len() == 2 && rows.iter().all(|row| row.reported_at_ms.is_some()) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "woken delivery was not reported"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        handle.abort();
        let keys: Vec<String> = transport
            .queries()
            .into_iter()
            .map(|(key, _)| key)
            .collect();
        assert_eq!(keys, vec![DEVICE_KEY, FLEET_KEY, DEVICE_KEY, FLEET_KEY]);
    }

    #[tokio::test]
    async fn a_busy_or_restarted_device_keeps_the_delivery_pending() {
        let dir = tempfile::tempdir().unwrap();
        let (log, _lines) = log_capture();
        let mut store = open_store(&dir.path().join("phone.db")).await;
        let package = cache_fixture(&mut store, "pi-os-v1.nixyota", 100).await;
        store
            .insert_ota_delivery(DEVICE, &package.sha256, 1, 1_000)
            .await
            .unwrap();
        let shared = shared_store(store);
        let size = fixture("pi-os-v1.nixyota").len();
        let rejected = |reason| commit_reply("rejected", reason, "", 0, None);
        let mut results = vec![rejected("busy")];
        // Busy at commit, then a device that restarted before the commit.
        results.extend([begin_ready(1), chunk_ok(size as u64), rejected("busy")]);
        results.extend([begin_ready(1), chunk_ok(size as u64), rejected("no_begin")]);
        results.extend([begin_ready(1), chunk_ok(size as u64)]);
        results.push(commit_reply("installed", "", "ok", 1, None));
        let transport = FakeTransport::new(results);
        let mut task = DeliveryTask::new(Arc::clone(&shared), log, size);
        for expected_pending in [true, true, false] {
            let attempt = task
                .deliver_next(&transport, Instant::now(), &mut BTreeSet::new())
                .await
                .unwrap();
            assert_eq!(
                matches!(attempt, DeliveryAttempt::Pending { .. }),
                expected_pending,
                "{attempt:?}"
            );
        }
        let rows = shared.lock().await.ota_deliveries().await.unwrap();
        assert_eq!(rows[0].state, OtaDeliveryState::Installed);
    }

    #[tokio::test]
    async fn a_silent_device_does_not_hold_up_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let (log, _lines) = log_capture();
        let mut store = open_store(&dir.path().join("phone.db")).await;
        let v1 = cache_fixture(&mut store, "pi-os-v1.nixyota", 100).await;
        let v5 = cache_fixture(&mut store, "pi-os-v5.nixyota", 101).await;
        for (device, sha256) in [
            ("mistyped", &v1.sha256),
            ("mistyped", &v5.sha256),
            (DEVICE, &v1.sha256),
        ] {
            store
                .insert_ota_delivery(device, sha256, 1, 1_000)
                .await
                .unwrap();
        }
        let shared = shared_store(store);
        let have = commit_reply("have", "", "", 1, Some(&v1.sha256));
        let transport = FakeTransport::new(vec![no_reply(), have]);
        let mut task = DeliveryTask::new(Arc::clone(&shared), log, 512);
        let mut waiting = BTreeSet::new();
        let mut attempts = Vec::new();
        loop {
            let attempt = task
                .deliver_next(&transport, Instant::now(), &mut waiting)
                .await
                .unwrap();
            if attempt == DeliveryAttempt::Idle {
                break;
            }
            attempts.push(attempt);
        }
        assert!(matches!(attempts[0], DeliveryAttempt::Pending { .. }));
        assert_eq!(attempts[1..], [DeliveryAttempt::Terminal]);
        // The silent device was asked once, not once per delivery.
        assert_eq!(transport.queries().len(), 2);
        let rows = shared.lock().await.ota_deliveries().await.unwrap();
        assert_eq!(rows[2].state, OtaDeliveryState::Installed);
    }

    #[tokio::test]
    async fn run_delivery_task_does_nothing_when_ota_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let (log, _lines) = log_capture();
        let mut store = open_store(&dir.path().join("phone.db")).await;
        let package = cache_fixture(&mut store, "pi-os-v1.nixyota", 100).await;
        store
            .insert_ota_delivery(DEVICE, &package.sha256, 1, 1_000)
            .await
            .unwrap();
        let shared = shared_store(store);
        let ota = Arc::new(OtaState::disabled());
        let wake = ota.wake();
        let transport = Arc::new(FakeTransport::new(vec![]));
        let task_transport = Arc::clone(&transport);
        let handle = tokio::spawn(async move {
            let _ = run_delivery_task(task_transport.as_ref(), shared, ota, log, wake).await;
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(transport.queries().is_empty());
        handle.abort();
    }
}
