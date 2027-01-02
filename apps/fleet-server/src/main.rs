//! Receives gateway telemetry, acknowledges durable commits, and exposes a
//! bounded recent history over HTTP backed by SQLite when `--db` is set. Also
//! publishes desired reporting configurations and tracks node-confirmed
//! applied configs, and detects faults of the nodes given with `--device`.

mod faults;
mod settings;

use axum::{
    Json, Router,
    body::Bytes,
    extract::{
        DefaultBodyLimit, Path as UrlPath, State,
        rejection::{BytesRejection, FailedToBufferBody, JsonRejection},
    },
    http::{StatusCode, header::CACHE_CONTROL},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use device_description::Device;
use faults::Watch;
use inference::{Engine as InferenceEngine, EvaluationReport, ModelArtifact};
use node_faults::Fault;
use ota::{Manifest, Package, PackageKind, TrustStore};
use serde::{Deserialize, Serialize};
use settings::Settings;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    error::Error,
    net::SocketAddr,
    num::NonZeroU32,
    path::{Path, PathBuf},
    str::FromStr,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use storage::{
    AdvisoryRecord, AdvisoryRouting, AppliedConfig, ConfidenceBand, DeliveryAck, DeliveryOutcome,
    DesiredConfig, DesiredResult, DeviceState, HeartbeatReport, IngestOutcome, OtaDeviceStatus,
    OtaKind, OtaPackageMeta, OtaStatus, RejectReason, Rollout, RolloutDevice, RolloutError,
    RolloutEvent, RolloutState, Storage, StorageError,
};
use tokio::{net::TcpListener, sync::Mutex};
use tower_http::services::ServeDir;
use wire_protocol::{
    Ack, AckRecords, MAX_ACK_RECORDS, Message, NodeId, Reading, RecordId, ReportingConfig, decode,
    decode_prefix, encode,
};

const HISTORY_LIMIT: usize = 128;
const STALE_AFTER: Duration = Duration::from_secs(5);
const DEFAULT_ADDR: &str = "127.0.0.1:8080";
const DB_FLAG: &str = "--db";
const DB_INLINE_FLAG: &str = "--db=";
const DB_PATH_ENV: &str = "NIXY_DB_PATH";
const DEVICE_FLAG: &str = "--device";
/// How often to look for silent nodes.
const SILENCE_CHECK: Duration = Duration::from_millis(100);
/// How often to look for nodes that lost their settings.
const SETTINGS_CHECK: Duration = Duration::from_secs(1);
const DROP_FIRST_ACK_FLAG: &str = "--drop-first-ack";
/// Environment variable that overrides the repository root for locating the dashboard.
const NIXY_ROOT_ENV: &str = "NIXY_ROOT";
/// Zenoh key carrying telemetry queries from the gateway and ack replies from the server.
const TELEMETRY_KEY: &str = "bench/gateway/telemetry";
/// Zenoh key on which the fleet server publishes desired `ReportingConfig` messages.
const CONFIG_KEY: &str = "bench/nodes/config";
/// Zenoh key on which nodes publish confirmed `AppliedConfig` messages.
const APPLIED_CONFIG_KEY: &str = "bench/nodes/config-applied";
/// Zenoh key for native-to-native JSON config control queries (schema 1).
const GATEWAY_CONFIG_KEY: &str = "bench/gateway/config";
/// Schema version of the `bench/gateway/config` request and reply envelope.
const GATEWAY_CONFIG_SCHEMA: u32 = 1;
/// Maximum length in bytes of a version-2 acknowledgment frame carrying
/// [`MAX_ACK_RECORDS`] record IDs.
const ACK_FRAME_MAX_LEN: usize = 1 + 1 + 16 + 1 + MAX_ACK_RECORDS * 16;
/// Zenoh key for native-to-native JSON OTA queries (schema 1).
const GATEWAY_OTA_KEY: &str = "bench/gateway/ota";
/// Schema version of the OTA HTTP and Zenoh JSON envelopes.
const OTA_SCHEMA: u32 = 1;
const OTA_TRUSTED_KEYS_FLAG: &str = "--ota-trusted-keys";
const OTA_TRUSTED_KEYS_INLINE_FLAG: &str = "--ota-trusted-keys=";
const OTA_MAX_PACKAGE_BYTES_FLAG: &str = "--ota-max-package-bytes";
const OTA_MAX_PACKAGE_BYTES_INLINE_FLAG: &str = "--ota-max-package-bytes=";
const CHUNK_SIZE_FLAG: &str = "--chunk-size";
const CHUNK_SIZE_INLINE_FLAG: &str = "--chunk-size=";
const HEARTBEAT_TIMEOUT_MS_FLAG: &str = "--heartbeat-timeout-ms";
const HEARTBEAT_TIMEOUT_MS_INLINE_FLAG: &str = "--heartbeat-timeout-ms=";
const HEARTBEAT_SWEEP_MS_FLAG: &str = "--heartbeat-sweep-ms";
const HEARTBEAT_SWEEP_MS_INLINE_FLAG: &str = "--heartbeat-sweep-ms=";
/// Default maximum `POST /ota/packages` body size (64 MiB).
const DEFAULT_OTA_MAX_PACKAGE_BYTES: usize = 67_108_864;
/// Default OTA chunk size in bytes.
const DEFAULT_CHUNK_SIZE: usize = 16_384;
/// Allowed range for `--chunk-size`.
const MIN_CHUNK_SIZE: usize = 1;
const MAX_CHUNK_SIZE: usize = 65_536;
/// Default silence window after which a device heartbeat is stale.
const DEFAULT_HEARTBEAT_TIMEOUT_MS: u64 = 15_000;
/// Default heartbeat sweep interval.
const DEFAULT_HEARTBEAT_SWEEP_MS: u64 = 1_000;
/// Error detail returned by OTA endpoints when OTA is disabled.
const OTA_DISABLED_DETAIL: &str = "OTA requires --db and --ota-trusted-keys";
/// Schema version of the `GET /advisories` payload and the `model` manifest.
const ADVISORY_SCHEMA: u32 = 1;
/// Target string a `model` package must name to load in `fleet-server`.
const ADVISORY_MODEL_TARGET: &str = "fleet-server";
const ADVISORY_MODEL_PACKAGE_FLAG: &str = "--advisory-model-package";
const ADVISORY_MODEL_PACKAGE_INLINE_FLAG: &str = "--advisory-model-package=";
const ADVISORY_CANARY_NODE_FLAG: &str = "--advisory-canary-node";
const ADVISORY_CANARY_NODE_INLINE_FLAG: &str = "--advisory-canary-node=";
const READINGS_MAX_ROWS_FLAG: &str = "--readings-max-rows";
const READINGS_MAX_ROWS_INLINE_FLAG: &str = "--readings-max-rows=";
const READINGS_MAX_ROWS_ENV: &str = "NIXY_READINGS_MAX_ROWS";
const ADVISORIES_MAX_ROWS_FLAG: &str = "--advisories-max-rows";
const ADVISORIES_MAX_ROWS_INLINE_FLAG: &str = "--advisories-max-rows=";
const ADVISORIES_MAX_ROWS_ENV: &str = "NIXY_ADVISORIES_MAX_ROWS";
/// Default row cap for the SQLite `readings` table (§4.6.2).
const DEFAULT_READINGS_MAX_ROWS: u64 = 10_000_000;
/// Default row cap for the SQLite `advisories` table (§4.6.2).
const DEFAULT_ADVISORIES_MAX_ROWS: u64 = 100_000;

type SharedState = Arc<FleetState>;
type SharedConfig = Arc<Mutex<ConfigState>>;
type SharedOta = Arc<OtaState>;
/// Sink for fleet-server log lines; production writes each line to stderr.
type Logger = Arc<dyn Fn(&str) + Send + Sync>;

/// Value-taking flags that also accept an inline `--flag=value` form.
const INLINE_FLAGS: [(&str, &str); 10] = [
    (DB_INLINE_FLAG, DB_FLAG),
    (OTA_TRUSTED_KEYS_INLINE_FLAG, OTA_TRUSTED_KEYS_FLAG),
    (
        OTA_MAX_PACKAGE_BYTES_INLINE_FLAG,
        OTA_MAX_PACKAGE_BYTES_FLAG,
    ),
    (CHUNK_SIZE_INLINE_FLAG, CHUNK_SIZE_FLAG),
    (HEARTBEAT_TIMEOUT_MS_INLINE_FLAG, HEARTBEAT_TIMEOUT_MS_FLAG),
    (HEARTBEAT_SWEEP_MS_INLINE_FLAG, HEARTBEAT_SWEEP_MS_FLAG),
    (
        ADVISORY_MODEL_PACKAGE_INLINE_FLAG,
        ADVISORY_MODEL_PACKAGE_FLAG,
    ),
    (ADVISORY_CANARY_NODE_INLINE_FLAG, ADVISORY_CANARY_NODE_FLAG),
    (READINGS_MAX_ROWS_INLINE_FLAG, READINGS_MAX_ROWS_FLAG),
    (ADVISORIES_MAX_ROWS_INLINE_FLAG, ADVISORIES_MAX_ROWS_FLAG),
];

/// Relative components from the repository root to the built dashboard assets.
const DASHBOARD_DIST: [&str; 3] = ["apps", "dashboard", "dist"];

/// Returns `<repo_root>/apps/dashboard/dist`.
fn dashboard_dir_for(repo_root: &Path) -> PathBuf {
    repo_root
        .join(DASHBOARD_DIST[0])
        .join(DASHBOARD_DIST[1])
        .join(DASHBOARD_DIST[2])
}

/// Resolves the repository root from an explicit `NIXY_ROOT` value, the
/// executable path and the compile-time manifest directory.
///
/// Precedence:
/// 1. `NIXY_ROOT` when set and non-empty; it must be an absolute path.
/// 2. The repository root derived from the executable path
///    (`<repo>/target/<profile>/fleet-server`) when that root contains the
///    dashboard assets.
/// 3. The repository root derived from `CARGO_MANIFEST_DIR`
///    (`<repo>/apps/fleet-server`), which covers `cargo run` and `cargo test`.
fn resolve_repo_root_with(
    env_override: Option<&str>,
    exe_path: Option<&Path>,
    manifest_dir: &Path,
) -> Result<PathBuf, String> {
    if let Some(root) = env_override.filter(|value| !value.is_empty()) {
        let path = PathBuf::from(root);
        if !path.is_absolute() {
            return Err(format!(
                "{NIXY_ROOT_ENV} must be an absolute path, got: {}",
                path.display()
            ));
        }
        return Ok(path);
    }

    if let Some(exe) = exe_path
        && let Some(repo_root) = exe.parent().and_then(Path::parent).and_then(Path::parent)
        && dashboard_dir_for(repo_root).is_dir()
    {
        return Ok(repo_root.to_path_buf());
    }

    // `CARGO_MANIFEST_DIR` points at `<repo>/apps/fleet-server`; the repository
    // root is two levels above it.
    Ok(manifest_dir
        .parent()
        .and_then(Path::parent)
        .map_or_else(|| manifest_dir.to_path_buf(), Path::to_path_buf))
}

/// Resolves the repository root using the process environment.
fn resolve_repo_root() -> Result<PathBuf, String> {
    let env_override = std::env::var(NIXY_ROOT_ENV).ok();
    let exe = std::env::current_exe().ok();
    resolve_repo_root_with(
        env_override.as_deref(),
        exe.as_deref(),
        Path::new(env!("CARGO_MANIFEST_DIR")),
    )
}

/// Builds the absolute dashboard `dist` path under `repo_root` and verifies it
/// is an existing directory, naming the resolved path in the error otherwise.
fn resolve_dashboard_dir_with(repo_root: &Path) -> Result<PathBuf, String> {
    let dashboard_dir = dashboard_dir_for(repo_root);
    if !dashboard_dir.exists() {
        return Err(format!(
            "dashboard directory not found at {} (repository root resolved to {}); set {NIXY_ROOT_ENV} to the repository root",
            dashboard_dir.display(),
            repo_root.display()
        ));
    }
    if !dashboard_dir.is_dir() {
        return Err(format!(
            "dashboard path is not a directory: {}",
            dashboard_dir.display()
        ));
    }
    Ok(dashboard_dir)
}

/// Resolves the absolute dashboard `dist` directory from the environment.
fn resolve_dashboard_dir() -> Result<PathBuf, String> {
    resolve_dashboard_dir_with(&resolve_repo_root()?)
}

/// In-memory reading window used when no database is configured.
#[derive(Default)]
struct MemoryHistory {
    readings: VecDeque<Reading>,
    seen: BTreeSet<([u8; 16], [u8; 16])>,
    faults: VecDeque<Fault>,
    advisories: VecDeque<AdvisoryRecord>,
    advisory_seen: BTreeSet<String>,
}

impl MemoryHistory {
    /// Inserts a deduplicated reading into the bounded window, returning
    /// whether it was accepted.
    #[cfg(test)]
    fn insert(&mut self, reading: Reading) -> bool {
        self.insert_capped(reading, HISTORY_LIMIT).0
    }

    /// Inserts a deduplicated reading, evicting the oldest entries beyond
    /// `max_rows`. Returns whether the reading was new and how many entries
    /// were evicted.
    fn insert_capped(&mut self, reading: Reading, max_rows: usize) -> (bool, u64) {
        let key = (reading.node.0, reading.record.0);
        if self.seen.contains(&key) {
            return (false, 0);
        }
        self.seen.insert(key);
        self.readings.push_back(reading);
        let mut evicted = 0;
        while self.readings.len() > max_rows.max(1) {
            if let Some(oldest) = self.readings.pop_front() {
                self.seen.remove(&(oldest.node.0, oldest.record.0));
                evicted += 1;
            }
        }
        (true, evicted)
    }

    /// Inserts an advisory into the bounded window, returning whether its ID
    /// was new.
    fn insert_advisory(&mut self, advisory: &AdvisoryRecord, max_rows: usize) -> bool {
        if self.advisory_seen.contains(&advisory.advisory_id) {
            return false;
        }
        self.advisory_seen.insert(advisory.advisory_id.clone());
        self.advisories.push_back(advisory.clone());
        while self.advisories.len() > max_rows.max(1) {
            if let Some(oldest) = self.advisories.pop_front() {
                self.advisory_seen.remove(&oldest.advisory_id);
            }
        }
        true
    }

    /// Inserts a fault, returning whether its ID is new.
    fn insert_fault(&mut self, fault: &Fault) -> bool {
        if self
            .faults
            .iter()
            .any(|known| known.fault_id == fault.fault_id)
        {
            return false;
        }
        if self.faults.len() == HISTORY_LIMIT {
            self.faults.pop_front();
        }
        self.faults.push_back(fault.clone());
        true
    }
}

/// Storage backend for committed readings.
enum Backend {
    /// Bounded in-memory window used when `--db` and `NIXY_DB_PATH` are unset.
    Memory(Arc<Mutex<MemoryHistory>>),
    /// Durable SQLite store configured with `--db` or `NIXY_DB_PATH`.
    Sqlite(Arc<StdMutex<Storage>>),
}

/// Shared ingestion state: reading store, freshness marker, and bench fault toggle.
struct FleetState {
    backend: Backend,
    /// Nodes watched for faults; one writer at a time keeps their order.
    watches: Mutex<Vec<Watch>>,
    /// Which nodes still run their settings; shared with [`ConfigState`].
    settings: Arc<StdMutex<Settings>>,
    last_received: StdMutex<Option<Instant>>,
    drop_first_ack: bool,
    first_ack_dropped: AtomicBool,
    /// Verified advisory model and per-node scoring engine; `None` when
    /// `--advisory-model-package` is unset.
    advisory: Option<AdvisoryState>,
    /// Cap for the SQLite `readings` table (`--readings-max-rows`).
    readings_max_rows: u64,
    /// Cap for the SQLite `advisories` table (`--advisories-max-rows`).
    advisories_max_rows: u64,
    /// Last known SQLite row counts, kept in sync under the storage mutex so
    /// eviction counts are exact without an extra `COUNT(*)` per insert.
    row_counts: Arc<StdMutex<RowCounts>>,
    /// Test-only fault that fails one ingest after `ok_ingests` successes.
    #[cfg(test)]
    ingest_fault: StdMutex<Option<IngestFault>>,
    /// Test-only single-shot advisory storage failure.
    #[cfg(test)]
    advisory_storage_fault: StdMutex<Option<String>>,
}

/// Last known SQLite row counts for the capped tables.
#[derive(Debug, Default)]
struct RowCounts {
    readings: Option<u64>,
    advisories: Option<u64>,
}

/// Verified advisory model, canary scope, and per-node EWMA scoring engine.
struct AdvisoryState {
    model_id: String,
    model_version: u32,
    model_sha256: String,
    algorithm: String,
    /// When set, only readings from this node are scored and emitted.
    canary_node: Option<[u8; 16]>,
    /// One `EwmaState` per node inside the shared inference [`InferenceEngine`].
    engine: StdMutex<InferenceEngine>,
}

impl AdvisoryState {
    fn new(model: LoadedAdvisory, canary_node: Option<[u8; 16]>) -> Self {
        Self {
            model_id: model.model_id,
            model_version: model.model_version,
            model_sha256: model.model_sha256,
            algorithm: model.algorithm,
            canary_node,
            engine: StdMutex::new(model.engine),
        }
    }
}

/// Metadata and scoring engine returned by [`load_advisory_model`].
struct LoadedAdvisory {
    model_id: String,
    model_version: u32,
    model_sha256: String,
    algorithm: String,
    engine: InferenceEngine,
}

/// Test-only single-shot ingest failure injected into a [`FleetState`].
#[cfg(test)]
struct IngestFault {
    ok_ingests: usize,
    ingests: usize,
    error: StorageError,
}

impl FleetState {
    fn memory(drop_first_ack: bool) -> Self {
        Self::new(
            Backend::Memory(Arc::new(Mutex::new(MemoryHistory::default()))),
            drop_first_ack,
        )
    }

    fn sqlite(storage: Storage, drop_first_ack: bool) -> Self {
        Self::new(
            Backend::Sqlite(Arc::new(StdMutex::new(storage))),
            drop_first_ack,
        )
    }

    fn new(backend: Backend, drop_first_ack: bool) -> Self {
        Self {
            backend,
            watches: Mutex::default(),
            settings: Arc::default(),
            last_received: StdMutex::new(None),
            drop_first_ack,
            first_ack_dropped: AtomicBool::new(false),
            advisory: None,
            readings_max_rows: DEFAULT_READINGS_MAX_ROWS,
            advisories_max_rows: DEFAULT_ADVISORIES_MAX_ROWS,
            row_counts: Arc::new(StdMutex::new(RowCounts::default())),
            #[cfg(test)]
            ingest_fault: StdMutex::new(None),
            #[cfg(test)]
            advisory_storage_fault: StdMutex::new(None),
        }
    }

    /// Applies the configured SQLite row caps.
    fn with_caps(mut self, readings_max_rows: u64, advisories_max_rows: u64) -> Self {
        self.readings_max_rows = readings_max_rows;
        self.advisories_max_rows = advisories_max_rows;
        self
    }

    /// Enables advisory inference with a verified model.
    fn with_advisory(mut self, advisory: Option<AdvisoryState>) -> Self {
        self.advisory = advisory;
        self
    }

    /// Durable storage handle when `--db` is set, shared with the config
    /// state so both use one SQLite connection.
    fn storage(&self) -> Option<Arc<StdMutex<Storage>>> {
        match &self.backend {
            Backend::Sqlite(storage) => Some(Arc::clone(storage)),
            Backend::Memory(_) => None,
        }
    }

    /// Watches `nodes` for faults, continuing from their stored readings.
    fn watch(mut self, mut nodes: Vec<Watch>, now_ms: i64) -> Result<Self, StorageError> {
        if let Backend::Sqlite(storage) = &self.backend {
            let storage = storage
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let applied = storage.applied_configs()?;
            for watch in &mut nodes {
                if let Some(config) = applied.iter().find(|config| config.node == watch.node()) {
                    watch.resume_interval(config.interval_ms);
                }
                if let Some((reading, received_at_ms)) = storage.last_reading(watch.node())? {
                    watch.resume(reading, received_at_ms, now_ms);
                }
            }
        }
        self.watches = Mutex::new(nodes);
        Ok(self)
    }

    /// Stores each fault and logs the ones that are new.
    async fn record_faults(&self, faults: Vec<Fault>, log: &Logger) -> Result<(), StorageError> {
        for fault in faults {
            let line = format!("Detected fault {}: {}", fault.fault_id, fault.detail);
            let new = match &self.backend {
                Backend::Memory(history) => history.lock().await.insert_fault(&fault),
                Backend::Sqlite(storage) => {
                    let storage = Arc::clone(storage);
                    join_storage(tokio::task::spawn_blocking(move || {
                        storage
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .record_fault(&fault)
                    }))
                    .await?
                }
            };
            if new {
                log(&line);
            }
        }
        Ok(())
    }

    /// Records a fault for each watched node that has gone silent.
    async fn check_silence(&self, now_ms: i64, log: &Logger) -> Result<(), StorageError> {
        for watch in self.watches.lock().await.iter_mut() {
            let mut next = watch.clone();
            if let Some(fault) = next.silence(now_ms) {
                self.record_faults(vec![fault], log).await?;
                *watch = next;
            }
        }
        Ok(())
    }

    /// Judges the node's later readings by the interval it confirmed.
    async fn note_applied(&self, config: &ReportingConfig, now_ms: i64) {
        for watch in self.watches.lock().await.iter_mut() {
            if watch.node() == config.node {
                watch.applied(config, now_ms);
            }
        }
    }

    /// Returns the most recent faults, oldest first.
    async fn recent_faults(&self) -> Result<Vec<Fault>, StorageError> {
        match &self.backend {
            Backend::Memory(history) => Ok(history.lock().await.faults.iter().cloned().collect()),
            Backend::Sqlite(storage) => {
                let storage = Arc::clone(storage);
                join_storage(tokio::task::spawn_blocking(move || {
                    storage
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .recent_faults(HISTORY_LIMIT)
                }))
                .await
            }
        }
    }

    /// Commits `reading`, refreshing freshness only when a new row is stored.
    /// Returns the outcome and how many oldest readings the cap evicted.
    async fn ingest(&self, reading: Reading, log: &Logger) -> Result<IngestOutcome, StorageError> {
        #[cfg(test)]
        {
            let mut fault = self
                .ingest_fault
                .lock()
                .expect("ingest fault mutex poisoned");
            let fire = fault
                .as_ref()
                .is_some_and(|pending| pending.ingests >= pending.ok_ingests);
            if fire {
                let pending = fault.take().expect("ingest fault is present");
                return Err(pending.error);
            }
            if let Some(pending) = fault.as_mut() {
                pending.ingests += 1;
            }
        }
        let outcome = match &self.backend {
            Backend::Memory(history) => {
                let mut history = history.lock().await;
                if history.insert_capped(reading, HISTORY_LIMIT).0 {
                    IngestOutcome::Inserted
                } else {
                    IngestOutcome::Duplicate
                }
            }
            Backend::Sqlite(storage) => {
                let storage = Arc::clone(storage);
                let counts = Arc::clone(&self.row_counts);
                let max_rows = self.readings_max_rows;
                let received_at_ms = now_unix_ms();
                let (outcome, evicted) = join_storage(tokio::task::spawn_blocking(
                    move || -> Result<(IngestOutcome, u64), StorageError> {
                        let mut guard = storage
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let mut counts = counts
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let before = match counts.readings {
                            Some(count) => count,
                            None => guard.count()?,
                        };
                        let outcome =
                            guard.ingest_capped(reading, received_at_ms, Some(max_rows))?;
                        let evicted = if outcome == IngestOutcome::Inserted {
                            let total = before.saturating_add(1);
                            let evicted = total.saturating_sub(max_rows);
                            counts.readings = Some(total.saturating_sub(evicted));
                            evicted
                        } else {
                            counts.readings = Some(before);
                            0
                        };
                        Ok((outcome, evicted))
                    },
                ))
                .await?;
                if evicted > 0 {
                    log(&format!(
                        "Evicted readings count={evicted} (readings max_rows={max_rows})"
                    ));
                }
                outcome
            }
        };
        if outcome == IngestOutcome::Inserted {
            self.note_received(Instant::now());
        }
        Ok(outcome)
    }

    /// Scores `reading` with the loaded advisory model, logs the alert, and
    /// stores the advisory best-effort. Advisory failures never fail ingest.
    async fn observe_advisory(&self, reading: &Reading, log: &Logger) {
        let Some(advisory) = self.advisory.as_ref() else {
            return;
        };
        if let Some(canary) = advisory.canary_node
            && canary != reading.node.0
        {
            return;
        }
        let emitted = advisory
            .engine
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .score(
                reading.node.0,
                reading.record.0,
                reading.temperature_centi_c,
            );
        let Some(emitted) = emitted else {
            return;
        };
        let record = AdvisoryRecord {
            advisory_id: emitted.advisory_id,
            model_id: emitted.model_id,
            model_version: emitted.model_version,
            model_sha256: advisory.model_sha256.clone(),
            node: NodeId(emitted.node),
            record: RecordId(emitted.record),
            detected_at_ms: now_unix_ms(),
            score_milli_sigma: emitted.score_milli_sigma,
            confidence: confidence_band(emitted.confidence),
            routing: advisory_routing(emitted.routing),
            detail: emitted.detail,
        };
        log(&format!(
            "Advisory alert advisory_id={} node={} record={} confidence={} routing={} score_milli_sigma={}",
            record.advisory_id,
            encode_hex(&record.node.0),
            encode_hex(&record.record.0),
            record.confidence.as_str(),
            record.routing.as_str(),
            record.score_milli_sigma,
        ));
        match self.record_advisory(record.clone()).await {
            Ok(evicted) if evicted > 0 => log(&format!(
                "Evicted advisories count={evicted} (advisories max_rows={})",
                self.advisories_max_rows
            )),
            Ok(_) => {}
            Err(detail) => log(&format!(
                "Advisory storage failed advisory_id={} detail={detail}",
                record.advisory_id
            )),
        }
    }

    /// Stores an advisory through the configured backend and returns how many
    /// oldest advisories the cap evicted.
    async fn record_advisory(&self, advisory: AdvisoryRecord) -> Result<u64, String> {
        #[cfg(test)]
        {
            let mut fault = self
                .advisory_storage_fault
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(detail) = fault.take() {
                return Err(detail);
            }
        }
        match &self.backend {
            Backend::Memory(history) => {
                // The 128-entry memory window evicts silently like the fault
                // window; only the SQLite table caps log evictions.
                history
                    .lock()
                    .await
                    .insert_advisory(&advisory, HISTORY_LIMIT);
                Ok(0)
            }
            Backend::Sqlite(storage) => {
                let storage = Arc::clone(storage);
                let counts = Arc::clone(&self.row_counts);
                let max_rows = self.advisories_max_rows;
                tokio::task::spawn_blocking(move || -> Result<u64, String> {
                    let mut guard = storage
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let mut counts = counts
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let before = match counts.advisories {
                        Some(count) => count,
                        None => guard
                            .count_advisories()
                            .map_err(|error| error.to_string())?,
                    };
                    let new = guard
                        .record_advisory_capped(&advisory, Some(max_rows))
                        .map_err(|error| error.to_string())?;
                    let evicted = if new {
                        let total = before.saturating_add(1);
                        let evicted = total.saturating_sub(max_rows);
                        counts.advisories = Some(total.saturating_sub(evicted));
                        evicted
                    } else {
                        counts.advisories = Some(before);
                        0
                    };
                    Ok(evicted)
                })
                .await
                .map_err(|error| format!("storage task failed: {error}"))?
            }
        }
    }

    /// Returns the most recent advisories, oldest first.
    async fn recent_advisories(&self) -> Result<Vec<AdvisoryRecord>, String> {
        match &self.backend {
            Backend::Memory(history) => {
                Ok(history.lock().await.advisories.iter().cloned().collect())
            }
            Backend::Sqlite(storage) => {
                let storage = Arc::clone(storage);
                tokio::task::spawn_blocking(move || {
                    storage
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .recent_advisories(HISTORY_LIMIT)
                        .map_err(|error| error.to_string())
                })
                .await
                .map_err(|error| format!("storage task failed: {error}"))?
            }
        }
    }

    /// Builds the `GET /advisories` schema-1 payload.
    async fn advisories_payload(&self) -> Result<AdvisoriesPayload, String> {
        let Some(advisory) = self.advisory.as_ref() else {
            return Ok(AdvisoriesPayload {
                schema: ADVISORY_SCHEMA,
                enabled: false,
                model: None,
                scope: None,
                advisories: Vec::new(),
            });
        };
        let advisories = self
            .recent_advisories()
            .await?
            .iter()
            .map(AdvisoryPayload::from)
            .collect();
        Ok(AdvisoriesPayload {
            schema: ADVISORY_SCHEMA,
            enabled: true,
            model: Some(AdvisoryModelPayload {
                model_id: advisory.model_id.clone(),
                model_version: advisory.model_version,
                model_sha256: advisory.model_sha256.clone(),
                algorithm: advisory.algorithm.clone(),
            }),
            scope: Some(AdvisoryScopePayload::from(advisory.canary_node)),
            advisories,
        })
    }

    /// Returns the most recent readings in ascending insertion order.
    async fn recent_readings(&self) -> Result<Vec<Reading>, StorageError> {
        match &self.backend {
            Backend::Memory(history) => Ok(history.lock().await.readings.iter().copied().collect()),
            Backend::Sqlite(storage) => {
                let storage = Arc::clone(storage);
                join_storage(tokio::task::spawn_blocking(move || {
                    storage
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .recent(HISTORY_LIMIT)
                }))
                .await
            }
        }
    }

    fn lock_last_received(&self) -> std::sync::MutexGuard<'_, Option<Instant>> {
        self.last_received
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn note_received(&self, received_at: Instant) {
        *self.lock_last_received() = Some(received_at);
    }

    fn telemetry_status(&self, now: Instant) -> &'static str {
        match *self.lock_last_received() {
            None => "waiting",
            Some(received_at) if now.saturating_duration_since(received_at) >= STALE_AFTER => {
                "stale"
            }
            Some(_) => "live",
        }
    }

    /// Returns `true` exactly once when `--drop-first-ack` is enabled.
    fn take_drop_first_ack(&self) -> bool {
        self.drop_first_ack && !self.first_ack_dropped.swap(true, Ordering::SeqCst)
    }
}

/// Awaits a blocking storage task, turning a panicked or cancelled task into
/// an error instead of aborting the server.
async fn join_storage<T>(
    task: tokio::task::JoinHandle<Result<T, StorageError>>,
) -> Result<T, StorageError> {
    task.await.map_err(|error| StorageError::TaskFailed {
        detail: error.to_string(),
    })?
}

/// Settings are plain records, so they stay usable if a holder panicked.
fn lock_settings(settings: &StdMutex<Settings>) -> std::sync::MutexGuard<'_, Settings> {
    settings
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

/// Formats bytes as lowercase hex characters.
fn encode_hex_slice(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Formats a 16-byte identifier as 32 lowercase hex characters.
fn encode_hex(bytes: &[u8; 16]) -> String {
    encode_hex_slice(bytes)
}

fn outcome_label(outcome: IngestOutcome) -> &'static str {
    match outcome {
        IngestOutcome::Inserted => "new",
        IngestOutcome::Duplicate => "duplicate",
    }
}

/// Encodes one version-2 acknowledgment frame carrying every committed record.
///
/// Fails for an empty batch, more than [`MAX_ACK_RECORDS`] records, or a
/// frame that does not fit the buffer; [`decode_telemetry_batch`] already
/// rules out the first two for the query handler.
fn encode_ack(readings: &[Reading]) -> Result<Vec<u8>, String> {
    let node = readings
        .first()
        .ok_or("a telemetry batch carries at least one reading")?
        .node;
    let mut records = AckRecords::new();
    for reading in readings {
        records
            .push(reading.record)
            .map_err(|error| error.to_string())?;
    }
    let mut buffer = [0u8; ACK_FRAME_MAX_LEN];
    encode(&Message::Ack(Ack { node, records }), &mut buffer)
        .map(|bytes| bytes.to_vec())
        .map_err(|error| error.to_string())
}

/// Formats the `--drop-first-ack` fault line for a dropped batch reply.
fn dropped_ack_line(readings: &[Reading]) -> String {
    let Some(first) = readings.first() else {
        return "Bench fault: dropped ack for an empty batch".to_string();
    };
    let node = encode_hex(&first.node.0);
    match readings {
        [reading] => format!(
            "Bench fault: dropped ack node={node} record={}",
            encode_hex(&reading.record.0)
        ),
        many => format!(
            "Bench fault: dropped ack node={node} records={}",
            many.len()
        ),
    }
}

/// Reply produced by the telemetry query handler.
#[derive(Debug, PartialEq, Eq)]
enum QueryReply {
    /// Reply on the telemetry key with these encoded version-2 `Ack` bytes.
    Ack(Vec<u8>),
    /// Bench fault: the batch was committed but the reply is dropped.
    DropAck,
    /// The payload was not 1..=16 version-1 telemetry frames for one node.
    InvalidTelemetry,
    /// A durable commit failed; the query is never acknowledged.
    StorageError,
    /// The committed batch could not be encoded as an acknowledgment.
    EncodingError,
}

/// Commits `reading` with the faults it reveals, and logs the outcome required
/// by the replay checks.
///
/// The faults go first and the watch advances last. When either write fails,
/// the gateway sends the reading again and the same faults are found again.
async fn commit_and_log(
    state: &FleetState,
    reading: Reading,
    received_at_ms: i64,
    log: &Logger,
) -> Result<IngestOutcome, StorageError> {
    let mut watches = state.watches.lock().await;
    let watch = watches
        .iter_mut()
        .find(|watch| watch.node() == reading.node);
    let mut next = watch.as_deref().cloned();
    if let Some(next) = &mut next {
        let faults = next.reading(&reading, received_at_ms, now_unix_ms());
        state.record_faults(faults, log).await?;
    }
    let outcome = state.ingest(reading, log).await?;
    if let (Some(watch), Some(next)) = (watch, next) {
        *watch = next;
    }
    log(&format!(
        "Committed node={} record={} outcome={}",
        encode_hex(&reading.node.0),
        encode_hex(&reading.record.0),
        outcome_label(outcome),
    ));
    if outcome == IngestOutcome::Inserted {
        state.observe_advisory(&reading, log).await;
    }
    Ok(outcome)
}

/// Decodes 1..=16 concatenated version-1 `Telemetry` frames for one node.
///
/// Returns `None` for an empty payload, more than [`MAX_ACK_RECORDS`] frames,
/// trailing garbage, a non-telemetry frame, or frames that name different
/// nodes.
fn decode_telemetry_batch(payload: &[u8]) -> Option<Vec<Reading>> {
    let mut readings: Vec<Reading> = Vec::new();
    let mut remaining = payload;
    while !remaining.is_empty() {
        if readings.len() == MAX_ACK_RECORDS {
            return None;
        }
        let Ok((Message::Telemetry(reading), rest)) = decode_prefix(remaining) else {
            return None;
        };
        if let Some(first) = readings.first()
            && first.node != reading.node
        {
            return None;
        }
        readings.push(reading);
        remaining = rest;
    }
    if readings.is_empty() {
        return None;
    }
    Some(readings)
}

/// Decodes when the gateway received each of `count` frames: big-endian Unix
/// milliseconds in frame order.
///
/// Uses the current time when the attachment does not fit the batch, so an
/// older gateway still delivers telemetry.
fn decode_received_at(attachment: Option<&[u8]>, count: usize) -> Vec<i64> {
    let (times, rest) = attachment.unwrap_or_default().as_chunks();
    if times.len() == count && rest.is_empty() {
        times.iter().map(|time| i64::from_be_bytes(*time)).collect()
    } else {
        vec![now_unix_ms(); count]
    }
}

/// Decodes 1..=16 telemetry frames, commits each, and only then builds the reply.
async fn handle_telemetry_query(
    state: &FleetState,
    payload: &[u8],
    received_at: Option<&[u8]>,
    log: &Logger,
) -> QueryReply {
    let Some(readings) = decode_telemetry_batch(payload) else {
        return QueryReply::InvalidTelemetry;
    };
    let received_at_ms = decode_received_at(received_at, readings.len());
    for (reading, received_at_ms) in readings.iter().zip(received_at_ms) {
        lock_settings(&state.settings).heard(reading, received_at_ms, now_unix_ms());
        if let Err(error) = commit_and_log(state, *reading, received_at_ms, log).await {
            log(&format!("Storage ingest failed: {error}"));
            return QueryReply::StorageError;
        }
    }
    if state.take_drop_first_ack() {
        log(&dropped_ack_line(&readings));
        return QueryReply::DropAck;
    }
    match encode_ack(&readings) {
        Ok(bytes) => QueryReply::Ack(bytes),
        Err(error) => {
            log(&format!("Encoding ack failed: {error}"));
            QueryReply::EncodingError
        }
    }
}

/// Publishes one encoded `DesiredConfig` message on `bench/nodes/config`.
enum ConfigPublisher {
    /// Production publisher backed by the Zenoh session.
    Zenoh(zenoh::pubsub::Publisher<'static>),
    /// Test publisher that records the bytes it was asked to publish.
    #[cfg(test)]
    Recording(Arc<StdMutex<Vec<Vec<u8>>>>),
}

impl ConfigPublisher {
    /// Publishes `bytes` as one `DesiredConfig` message.
    async fn put(&self, bytes: &[u8]) -> Result<(), String> {
        match self {
            Self::Zenoh(publisher) => publisher
                .put(bytes)
                .await
                .map_err(|error| error.to_string()),
            #[cfg(test)]
            Self::Recording(published) => {
                published
                    .lock()
                    .expect("published mutex poisoned")
                    .push(bytes.to_vec());
                Ok(())
            }
        }
    }
}

/// Durable desired/applied configuration state for the fleet.
///
/// With `--db` every mutation goes through the `storage` config methods and
/// the maps mirror the rows loaded at startup. Without `--db` the maps alone
/// follow the same compare-and-swap rules.
struct ConfigState {
    publisher: ConfigPublisher,
    log: Logger,
    /// SQLite store used when `--db` is set.
    storage: Option<Arc<StdMutex<Storage>>>,
    /// Latest accepted desired config per node, keyed by node ID.
    desired: BTreeMap<[u8; 16], DesiredConfig>,
    /// Latest node-confirmed applied config per node, keyed by node ID.
    applied: BTreeMap<[u8; 16], AppliedConfig>,
    /// Which nodes still run their applied config; shared with [`FleetState`].
    settings: Arc<StdMutex<Settings>>,
    /// Test-only single-shot failure for the next desired config request.
    #[cfg(test)]
    request_fault: StdMutex<Option<StorageError>>,
}

impl ConfigState {
    /// Builds config state, loading stored desired and applied configs when
    /// `storage` is set.
    fn load(
        publisher: ConfigPublisher,
        storage: Option<Arc<StdMutex<Storage>>>,
        settings: Arc<StdMutex<Settings>>,
        log: Logger,
    ) -> Result<Self, StorageError> {
        let (desired, applied) = match &storage {
            Some(storage) => {
                let storage = storage
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                (storage.desired_configs()?, storage.applied_configs()?)
            }
            None => (Vec::new(), Vec::new()),
        };
        Ok(Self {
            publisher,
            log,
            storage,
            desired: desired
                .into_iter()
                .map(|config| (config.node.0, config))
                .collect(),
            applied: applied
                .into_iter()
                .map(|config| (config.node.0, config))
                .collect(),
            settings,
            #[cfg(test)]
            request_fault: StdMutex::new(None),
        })
    }

    /// Whether `config` is the node's stored applied configuration.
    fn applied_matches(&self, config: &ReportingConfig) -> bool {
        self.applied.get(&config.node.0).is_some_and(|applied| {
            applied.revision == config.revision.get()
                && applied.interval_ms == config.interval_ms.get()
        })
    }

    /// Explains why a requested configuration is outside the accepted range.
    fn check_limits(&self, config: &ReportingConfig) -> Result<(), String> {
        let node = &config.node.0;
        let desired = self.desired.get(node).map_or(0, |config| config.revision);
        let applied = self.applied.get(node).map_or(0, |config| config.revision);
        settings::check_limits(desired.max(applied), config.revision, config.interval_ms)
    }

    /// The newest settings of every node that must be sent them again now.
    fn take_due(&self, now_ms: i64) -> Vec<ReportingConfig> {
        let mut settings = lock_settings(&self.settings);
        let desired = self
            .desired
            .values()
            .filter(|desired| {
                self.applied
                    .get(&desired.node.0)
                    .is_none_or(|applied| applied.revision <= desired.revision)
            })
            .map(|desired| {
                let pending = self
                    .applied
                    .get(&desired.node.0)
                    .is_none_or(|applied| applied.revision < desired.revision);
                (
                    ConfigPayload::from(desired),
                    pending,
                    desired.requested_at_ms,
                )
            });
        let applied = self
            .applied
            .values()
            .filter(|applied| {
                self.desired
                    .get(&applied.node.0)
                    .is_none_or(|desired| desired.revision < applied.revision)
            })
            .map(|applied| (ConfigPayload::from(applied), false, applied.applied_at_ms));
        desired
            .chain(applied)
            .filter_map(|(payload, pending, since_ms)| {
                let config = payload.into_reporting_config().ok()?;
                settings
                    .take_due(&config, pending, since_ms, now_ms)
                    .then_some(config)
            })
            .collect()
    }

    /// Requests a desired configuration with the §4.6 compare-and-swap rules.
    async fn request_desired(
        &mut self,
        node: NodeId,
        base_revision: Option<u32>,
        revision: u32,
        interval_ms: u32,
    ) -> Result<DesiredResult, StorageError> {
        #[cfg(test)]
        {
            if let Some(error) = self
                .request_fault
                .lock()
                .expect("request fault mutex poisoned")
                .take()
            {
                return Err(error);
            }
        }
        let now_ms = now_unix_ms();
        let Some(storage) = self.storage.clone() else {
            return Ok(self.request_desired_in_memory(
                node,
                base_revision,
                revision,
                interval_ms,
                now_ms,
            ));
        };
        let result = join_storage(tokio::task::spawn_blocking(move || {
            storage
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .request_desired(node, base_revision, revision, interval_ms, now_ms)
        }))
        .await?;
        if let DesiredResult::Accepted { desired, .. } = &result {
            self.desired.insert(node.0, desired.clone());
        }
        Ok(result)
    }

    /// Applies the §4.6 compare-and-swap rules to the in-memory maps.
    fn request_desired_in_memory(
        &mut self,
        node: NodeId,
        base_revision: Option<u32>,
        revision: u32,
        interval_ms: u32,
        now_ms: i64,
    ) -> DesiredResult {
        let desired = self.desired.get(&node.0).cloned();
        let applied = self.applied.get(&node.0).cloned();
        let desired_revision = desired.as_ref().map_or(0, |config| config.revision);
        let applied_revision = applied.as_ref().map_or(0, |config| config.revision);
        if base_revision.is_some_and(|base| base != desired_revision) {
            return DesiredResult::Rejected {
                reason: RejectReason::BaseMismatch,
                desired,
                applied,
            };
        }
        if revision <= desired_revision.max(applied_revision) {
            return DesiredResult::Rejected {
                reason: RejectReason::RevisionNotNewer,
                desired,
                applied,
            };
        }
        let accepted = DesiredConfig {
            node,
            revision,
            interval_ms,
            requested_at_ms: now_ms,
        };
        self.desired.insert(node.0, accepted.clone());
        DesiredResult::Accepted {
            desired: accepted,
            applied,
        }
    }

    /// Upserts a node-confirmed applied configuration when it is newer than
    /// the stored applied revision, returning whether a row changed.
    async fn record_applied(
        &mut self,
        node: NodeId,
        revision: u32,
        interval_ms: u32,
    ) -> Result<bool, StorageError> {
        let now_ms = now_unix_ms();
        let Some(storage) = self.storage.clone() else {
            let newer = self
                .applied
                .get(&node.0)
                .is_none_or(|applied| revision > applied.revision);
            if newer {
                self.applied.insert(
                    node.0,
                    AppliedConfig {
                        node,
                        revision,
                        interval_ms,
                        applied_at_ms: now_ms,
                    },
                );
            }
            return Ok(newer);
        };
        let new = join_storage(tokio::task::spawn_blocking(move || {
            storage
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .record_applied(node, revision, interval_ms, now_ms)
        }))
        .await?;
        if new {
            self.applied.insert(
                node.0,
                AppliedConfig {
                    node,
                    revision,
                    interval_ms,
                    applied_at_ms: now_ms,
                },
            );
        }
        Ok(new)
    }
}

/// JSON request and response shape for reporting configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
struct ConfigPayload {
    node: [u8; 16],
    revision: u32,
    interval_ms: u32,
}

impl ConfigPayload {
    /// Validates the positive revision and interval required by the wire contract.
    fn into_reporting_config(self) -> Result<ReportingConfig, &'static str> {
        let revision =
            NonZeroU32::new(self.revision).ok_or("revision must be greater than zero")?;
        let interval_ms =
            NonZeroU32::new(self.interval_ms).ok_or("interval_ms must be greater than zero")?;
        Ok(ReportingConfig {
            node: NodeId(self.node),
            revision,
            interval_ms,
        })
    }
}

impl From<ReportingConfig> for ConfigPayload {
    fn from(config: ReportingConfig) -> Self {
        Self {
            node: config.node.0,
            revision: config.revision.get(),
            interval_ms: config.interval_ms.get(),
        }
    }
}

impl From<&DesiredConfig> for ConfigPayload {
    fn from(config: &DesiredConfig) -> Self {
        Self {
            node: config.node.0,
            revision: config.revision,
            interval_ms: config.interval_ms,
        }
    }
}

impl From<&AppliedConfig> for ConfigPayload {
    fn from(config: &AppliedConfig) -> Self {
        Self {
            node: config.node.0,
            revision: config.revision,
            interval_ms: config.interval_ms,
        }
    }
}

/// Picks the payload returned for a stale `POST /config`: the current desired
/// config, or the current applied config when no desired config exists.
fn stale_payload(
    desired: Option<&DesiredConfig>,
    applied: Option<&AppliedConfig>,
) -> Option<ConfigPayload> {
    desired
        .map(ConfigPayload::from)
        .or_else(|| applied.map(ConfigPayload::from))
}

async fn post_config(
    State(config): State<SharedConfig>,
    Json(payload): Json<ConfigPayload>,
) -> Result<Json<ConfigPayload>, (StatusCode, String)> {
    let desired = payload
        .into_reporting_config()
        .map_err(|message| (StatusCode::BAD_REQUEST, message.to_string()))?;
    let mut state = config.lock().await;
    state
        .check_limits(&desired)
        .map_err(|message| (StatusCode::BAD_REQUEST, message))?;
    let result = state
        .request_desired(
            desired.node,
            None,
            desired.revision.get(),
            desired.interval_ms.get(),
        )
        .await
        .map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed to store desired config: {error}"),
            )
        })?;
    match result {
        DesiredResult::Accepted { .. } => {
            let mut buffer = [0; 64];
            let bytes = encode(&Message::DesiredConfig(desired), &mut buffer).map_err(|error| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("failed to encode desired config: {error}"),
                )
            })?;
            state.publisher.put(bytes).await.map_err(|error| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("failed to publish desired config: {error}"),
                )
            })?;
            Ok(Json(ConfigPayload::from(desired)))
        }
        DesiredResult::Rejected {
            desired: current,
            applied,
            ..
        } => {
            let Some(current_payload) = stale_payload(current.as_ref(), applied.as_ref()) else {
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "rejected desired config has no stored config".to_string(),
                ));
            };
            let current_revision = current
                .as_ref()
                .map_or(0, |config| config.revision)
                .max(applied.as_ref().map_or(0, |config| config.revision));
            (state.log)(&format!(
                "Ignored stale desired config node={} revision={} current={}",
                encode_hex(&desired.node.0),
                desired.revision.get(),
                current_revision,
            ));
            Ok(Json(current_payload))
        }
    }
}

async fn configs(State(config): State<SharedConfig>) -> impl axum::response::IntoResponse {
    let state = config.lock().await;
    let settings = lock_settings(&state.settings);
    let applied = state
        .applied
        .values()
        .filter(|config| !settings.is_lost(&config.node.0))
        .map(ConfigPayload::from)
        .collect::<Vec<_>>();
    ([(CACHE_CONTROL.as_str(), "no-store")], Json(applied))
}

async fn configs_desired(State(config): State<SharedConfig>) -> impl axum::response::IntoResponse {
    let state = config.lock().await;
    let desired = state
        .desired
        .values()
        .map(ConfigPayload::from)
        .collect::<Vec<_>>();
    ([(CACHE_CONTROL.as_str(), "no-store")], Json(desired))
}

/// Persists one node-confirmed `AppliedConfig`, logs the outcome, and updates
/// the node's fault watch when the message matches the stored applied config.
async fn handle_applied_config(
    config: &mut ConfigState,
    fleet: &FleetState,
    applied: ReportingConfig,
    log: &Logger,
) -> Result<bool, StorageError> {
    let new = config
        .record_applied(
            applied.node,
            applied.revision.get(),
            applied.interval_ms.get(),
        )
        .await?;
    log(&format!(
        "Applied config node={} revision={} interval_ms={} outcome={}",
        encode_hex(&applied.node.0),
        applied.revision.get(),
        applied.interval_ms.get(),
        if new { "new" } else { "duplicate" },
    ));
    if config.applied_matches(&applied) {
        lock_settings(&config.settings).confirmed(applied.node, now_unix_ms());
        fleet.note_applied(&applied, now_unix_ms()).await;
    }
    Ok(new)
}

async fn ingest_applied(
    session: &zenoh::Session,
    config: SharedConfig,
    fleet: SharedState,
    log: &Logger,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let subscriber = session.declare_subscriber(APPLIED_CONFIG_KEY).await?;
    loop {
        let sample = subscriber.recv_async().await?;
        match decode(&sample.payload().to_bytes()) {
            Ok(Message::AppliedConfig(applied)) => {
                let mut state = config.lock().await;
                if let Err(error) = handle_applied_config(&mut state, &fleet, applied, log).await {
                    log(&format!("Storing applied config failed: {error}"));
                }
            }
            Ok(_) => eprintln!("Ignoring non-config message on {}", sample.key_expr()),
            Err(error) => eprintln!(
                "Ignoring invalid applied config on {}: {error}",
                sample.key_expr()
            ),
        }
    }
}

/// Publishes the settings again to every node that lost or missed them.
async fn send_due_settings(config: &ConfigState, now_ms: i64) {
    for due in config.take_due(now_ms) {
        let mut buffer = [0; 64];
        let sent = match encode(&Message::DesiredConfig(due), &mut buffer) {
            Ok(bytes) => config.publisher.put(bytes).await,
            Err(error) => Err(error.to_string()),
        };
        let node = encode_hex(&due.node.0);
        (config.log)(&match sent {
            Ok(()) => format!(
                "Sent desired config again node={node} revision={} interval_ms={}",
                due.revision, due.interval_ms
            ),
            Err(error) => format!("Sending desired config again failed node={node}: {error}"),
        });
    }
}

async fn watch_settings(config: SharedConfig) {
    let mut ticks = tokio::time::interval(SETTINGS_CHECK);
    loop {
        ticks.tick().await;
        send_due_settings(&*config.lock().await, now_unix_ms()).await;
    }
}

/// JSON request on `bench/gateway/config` (schema 1).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct GatewayConfigRequest {
    schema: u32,
    node: Vec<u8>,
    base_revision: u32,
    revision: u32,
    interval_ms: u32,
}

/// Desired or applied config snapshot carried in a gateway config reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct ConfigSnapshot {
    revision: u32,
    interval_ms: u32,
}

impl From<&DesiredConfig> for ConfigSnapshot {
    fn from(config: &DesiredConfig) -> Self {
        Self {
            revision: config.revision,
            interval_ms: config.interval_ms,
        }
    }
}

impl From<&AppliedConfig> for ConfigSnapshot {
    fn from(config: &AppliedConfig) -> Self {
        Self {
            revision: config.revision,
            interval_ms: config.interval_ms,
        }
    }
}

/// Outcome word in a `bench/gateway/config` reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum GatewayConfigOutcome {
    Accepted,
    Conflict,
    Invalid,
    Error,
}

/// JSON reply on `bench/gateway/config` (schema 1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct GatewayConfigReply {
    schema: u32,
    outcome: GatewayConfigOutcome,
    desired: Option<ConfigSnapshot>,
    applied: Option<ConfigSnapshot>,
    detail: String,
}

impl GatewayConfigReply {
    fn new(
        outcome: GatewayConfigOutcome,
        desired: Option<ConfigSnapshot>,
        applied: Option<ConfigSnapshot>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            schema: GATEWAY_CONFIG_SCHEMA,
            outcome,
            desired,
            applied,
            detail: detail.into(),
        }
    }
}

/// Formats a config revision for conflict logs, or `none` when absent.
fn revision_or_none(revision: Option<u32>) -> String {
    revision.map_or_else(|| "none".to_string(), |revision| revision.to_string())
}

/// Logs and builds an `invalid` reply for a malformed or out-of-range request.
fn gateway_config_invalid(
    state: &ConfigState,
    request: Option<&GatewayConfigRequest>,
    detail: String,
) -> GatewayConfigReply {
    match request {
        Some(request) => (state.log)(&format!(
            "Config request invalid node={} base={} revision={} interval_ms={} detail={detail}",
            encode_hex_slice(&request.node),
            request.base_revision,
            request.revision,
            request.interval_ms,
        )),
        None => (state.log)(&format!("Config request invalid detail={detail}")),
    }
    GatewayConfigReply::new(GatewayConfigOutcome::Invalid, None, None, detail)
}

/// Validated `bench/gateway/config` request ready for the compare-and-swap.
struct ValidatedGatewayConfig {
    node: NodeId,
    base_revision: u32,
    revision: NonZeroU32,
    interval_ms: NonZeroU32,
}

/// Parses and validates one `bench/gateway/config` payload, logging and
/// returning the `invalid` reply on the first failure.
fn validate_gateway_config_request(
    state: &ConfigState,
    payload: &[u8],
) -> Result<ValidatedGatewayConfig, GatewayConfigReply> {
    let request: GatewayConfigRequest = match serde_json::from_slice(payload) {
        Ok(request) => request,
        Err(error) => {
            return Err(gateway_config_invalid(
                state,
                None,
                format!("invalid json: {error}"),
            ));
        }
    };
    if request.schema != GATEWAY_CONFIG_SCHEMA {
        let detail = format!("unsupported schema: {}", request.schema);
        return Err(gateway_config_invalid(state, Some(&request), detail));
    }
    let node_bytes: [u8; 16] = match <[u8; 16]>::try_from(request.node.as_slice()) {
        Ok(node) => node,
        Err(_) => {
            let detail = format!("node must be 16 bytes, got {}", request.node.len());
            return Err(gateway_config_invalid(state, Some(&request), detail));
        }
    };
    let Some(revision) = NonZeroU32::new(request.revision) else {
        return Err(gateway_config_invalid(
            state,
            Some(&request),
            "revision must be greater than zero".to_string(),
        ));
    };
    let Some(interval_ms) = NonZeroU32::new(request.interval_ms) else {
        return Err(gateway_config_invalid(
            state,
            Some(&request),
            "interval_ms must be greater than zero".to_string(),
        ));
    };
    let node = NodeId(node_bytes);
    let limits = state.check_limits(&ReportingConfig {
        node,
        revision,
        interval_ms,
    });
    if let Err(detail) = limits {
        return Err(gateway_config_invalid(state, Some(&request), detail));
    }
    Ok(ValidatedGatewayConfig {
        node,
        base_revision: request.base_revision,
        revision,
        interval_ms,
    })
}

/// Logs and builds an `error` reply carrying the last known config snapshot.
fn gateway_config_error(
    state: &ConfigState,
    request: &ValidatedGatewayConfig,
    detail: String,
) -> GatewayConfigReply {
    (state.log)(&format!(
        "Config request error node={} base={} revision={} interval_ms={} detail={detail}",
        encode_hex(&request.node.0),
        request.base_revision,
        request.revision,
        request.interval_ms,
    ));
    GatewayConfigReply::new(
        GatewayConfigOutcome::Error,
        state.desired.get(&request.node.0).map(ConfigSnapshot::from),
        state.applied.get(&request.node.0).map(ConfigSnapshot::from),
        detail,
    )
}

/// Logs and builds a `conflict` reply for a rejected compare-and-swap.
fn gateway_config_conflict(
    state: &ConfigState,
    request: &ValidatedGatewayConfig,
    reason: RejectReason,
    desired: Option<&DesiredConfig>,
    applied: Option<&AppliedConfig>,
) -> GatewayConfigReply {
    let current_desired = desired.map_or(0, |config| config.revision);
    let current_applied = applied.map_or(0, |config| config.revision);
    let (reason_label, detail) = match reason {
        RejectReason::BaseMismatch => (
            "base_mismatch",
            format!(
                "base revision {} does not match current desired revision {current_desired}",
                request.base_revision
            ),
        ),
        RejectReason::RevisionNotNewer => (
            "revision_not_newer",
            format!(
                "revision {} is not newer than current revision {}",
                request.revision,
                current_desired.max(current_applied)
            ),
        ),
    };
    (state.log)(&format!(
        "Config request conflict node={} base={} revision={} reason={reason_label} current_desired={} current_applied={}",
        encode_hex(&request.node.0),
        request.base_revision,
        request.revision,
        revision_or_none(desired.map(|config| config.revision)),
        revision_or_none(applied.map(|config| config.revision)),
    ));
    GatewayConfigReply::new(
        GatewayConfigOutcome::Conflict,
        desired.map(ConfigSnapshot::from),
        applied.map(ConfigSnapshot::from),
        detail,
    )
}

/// Publishes the committed desired config as a v1 `DesiredConfig` and builds
/// the `accepted` reply; a publish failure becomes an `error` reply.
async fn accept_gateway_config(
    state: &ConfigState,
    request: &ValidatedGatewayConfig,
    desired: &DesiredConfig,
    applied: Option<&AppliedConfig>,
) -> GatewayConfigReply {
    let reporting = ReportingConfig {
        node: request.node,
        revision: request.revision,
        interval_ms: request.interval_ms,
    };
    let mut buffer = [0; 64];
    let bytes = match encode(&Message::DesiredConfig(reporting), &mut buffer) {
        Ok(bytes) => bytes,
        Err(error) => {
            let detail = format!("failed to encode desired config: {error}");
            return gateway_config_error(state, request, detail);
        }
    };
    if let Err(error) = state.publisher.put(bytes).await {
        let detail = format!("failed to publish desired config: {error}");
        return gateway_config_error(state, request, detail);
    }
    (state.log)(&format!(
        "Config request accepted node={} base={} revision={} interval_ms={}",
        encode_hex(&request.node.0),
        request.base_revision,
        request.revision,
        request.interval_ms,
    ));
    GatewayConfigReply::new(
        GatewayConfigOutcome::Accepted,
        Some(ConfigSnapshot::from(desired)),
        applied.map(ConfigSnapshot::from),
        "desired config accepted",
    )
}

/// Processes one `bench/gateway/config` payload under the config lock.
///
/// Validation failures reply `invalid`; compare-and-swap rejections reply
/// `conflict` with the current snapshot and publish nothing; an accepted
/// request commits through storage, publishes the v1 `DesiredConfig` on
/// `bench/nodes/config`, and only then replies `accepted`.
async fn handle_gateway_config_request(
    state: &mut ConfigState,
    payload: &[u8],
) -> GatewayConfigReply {
    let request = match validate_gateway_config_request(state, payload) {
        Ok(request) => request,
        Err(reply) => return reply,
    };
    let result = state
        .request_desired(
            request.node,
            Some(request.base_revision),
            request.revision.get(),
            request.interval_ms.get(),
        )
        .await;
    match result {
        Ok(DesiredResult::Accepted { desired, applied }) => {
            accept_gateway_config(state, &request, &desired, applied.as_ref()).await
        }
        Ok(DesiredResult::Rejected {
            reason,
            desired,
            applied,
        }) => gateway_config_conflict(state, &request, reason, desired.as_ref(), applied.as_ref()),
        Err(error) => {
            let detail = format!("storage error: {error}");
            gateway_config_error(state, &request, detail)
        }
    }
}

/// Locks the shared config state for the whole request so concurrent config
/// queries, `POST /config`, and `AppliedConfig` ingest serialize.
async fn process_gateway_config_request(
    config: &SharedConfig,
    payload: &[u8],
) -> GatewayConfigReply {
    let mut state = config.lock().await;
    handle_gateway_config_request(&mut state, payload).await
}

/// Serves `bench/gateway/config` JSON config control queries until the server
/// stops.
async fn serve_config_queries(
    session: &zenoh::Session,
    config: SharedConfig,
    log: &Logger,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let queryable = session.declare_queryable(GATEWAY_CONFIG_KEY).await?;
    loop {
        let query = queryable.recv_async().await?;
        let payload: Vec<u8> = query
            .payload()
            .map(|bytes| bytes.to_bytes().into_owned())
            .unwrap_or_default();
        let reply = process_gateway_config_request(&config, &payload).await;
        let bytes = match serde_json::to_vec(&reply) {
            Ok(bytes) => bytes,
            Err(error) => {
                log(&format!("Failed to encode config reply: {error}"));
                continue;
            }
        };
        if let Err(error) = query.reply(GATEWAY_CONFIG_KEY, bytes).await {
            log(&format!("Failed to send config reply: {error}"));
        }
    }
}

async fn serve_queries(
    session: &zenoh::Session,
    state: SharedState,
    log: &Logger,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let queryable = session.declare_queryable(TELEMETRY_KEY).await?;
    loop {
        let query = queryable.recv_async().await?;
        let payload: Vec<u8> = query
            .payload()
            .map(|bytes| bytes.to_bytes().into_owned())
            .unwrap_or_default();
        let received_at = query.attachment().map(|bytes| bytes.to_bytes());
        match handle_telemetry_query(&state, &payload, received_at.as_deref(), log).await {
            QueryReply::Ack(bytes) => {
                if let Err(error) = query.reply(TELEMETRY_KEY, bytes).await {
                    log(&format!("Failed to send ack reply: {error}"));
                }
            }
            QueryReply::DropAck => {}
            QueryReply::InvalidTelemetry => {
                if let Err(error) = query.reply_err(b"invalid telemetry").await {
                    log(&format!("Failed to send invalid telemetry reply: {error}"));
                }
            }
            QueryReply::StorageError => {
                if let Err(error) = query.reply_err(b"storage error").await {
                    log(&format!("Failed to send storage error reply: {error}"));
                }
            }
            QueryReply::EncodingError => {
                if let Err(error) = query.reply_err(b"ack encoding failed").await {
                    log(&format!("Failed to send ack encoding error reply: {error}"));
                }
            }
        }
    }
}

/// Looks for silent nodes until the server stops.
async fn watch_silence(state: SharedState, log: &Logger) {
    let mut ticks = tokio::time::interval(SILENCE_CHECK);
    loop {
        ticks.tick().await;
        if let Err(error) = state.check_silence(now_unix_ms(), log).await {
            // The next check finds the same fault again.
            log(&format!("Storing a fault failed: {error}"));
        }
    }
}

async fn faults(
    State(state): State<SharedState>,
) -> Result<impl axum::response::IntoResponse, (StatusCode, String)> {
    let faults = state.recent_faults().await.map_err(|error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to read faults: {error}"),
        )
    })?;
    Ok(([(CACHE_CONTROL.as_str(), "no-store")], Json(faults)))
}

async fn readings(
    State(state): State<SharedState>,
) -> Result<impl axum::response::IntoResponse, (StatusCode, String)> {
    let readings = state.recent_readings().await.map_err(|error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to read readings: {error}"),
        )
    })?;
    Ok((
        [
            (CACHE_CONTROL.as_str(), "no-store"),
            ("x-telemetry-status", state.telemetry_status(Instant::now())),
        ],
        Json(readings),
    ))
}

/// Maps an inference confidence band to the storage/HTTP band.
fn confidence_band(confidence: inference::Confidence) -> ConfidenceBand {
    match confidence {
        inference::Confidence::High => ConfidenceBand::High,
        inference::Confidence::Medium => ConfidenceBand::Medium,
        inference::Confidence::Low => ConfidenceBand::Low,
    }
}

/// Maps an inference routing decision to the storage/HTTP routing.
fn advisory_routing(routing: inference::Routing) -> AdvisoryRouting {
    match routing {
        inference::Routing::Advisory => AdvisoryRouting::Advisory,
        inference::Routing::NeedsHumanInspection => AdvisoryRouting::NeedsHumanInspection,
    }
}

/// `GET /advisories` schema-1 body (§4.6.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct AdvisoriesPayload {
    schema: u32,
    enabled: bool,
    model: Option<AdvisoryModelPayload>,
    scope: Option<AdvisoryScopePayload>,
    advisories: Vec<AdvisoryPayload>,
}

/// Model metadata in `GET /advisories`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct AdvisoryModelPayload {
    model_id: String,
    model_version: u32,
    model_sha256: String,
    algorithm: String,
}

/// Canary scope in `GET /advisories`: `kind` is `all` or `canary`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct AdvisoryScopePayload {
    kind: String,
    node: Option<[u8; 16]>,
}

impl From<Option<[u8; 16]>> for AdvisoryScopePayload {
    fn from(canary_node: Option<[u8; 16]>) -> Self {
        match canary_node {
            Some(node) => Self {
                kind: "canary".to_string(),
                node: Some(node),
            },
            None => Self {
                kind: "all".to_string(),
                node: None,
            },
        }
    }
}

/// One advisory entry in `GET /advisories`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct AdvisoryPayload {
    advisory_id: String,
    model_id: String,
    model_version: u32,
    model_sha256: String,
    node: [u8; 16],
    record: [u8; 16],
    detected_at_ms: i64,
    score_milli_sigma: u64,
    confidence: String,
    routing: String,
    detail: String,
}

impl From<&AdvisoryRecord> for AdvisoryPayload {
    fn from(record: &AdvisoryRecord) -> Self {
        Self {
            advisory_id: record.advisory_id.clone(),
            model_id: record.model_id.clone(),
            model_version: record.model_version,
            model_sha256: record.model_sha256.clone(),
            node: record.node.0,
            record: record.record.0,
            detected_at_ms: record.detected_at_ms,
            score_milli_sigma: record.score_milli_sigma,
            confidence: record.confidence.as_str().to_string(),
            routing: record.routing.as_str().to_string(),
            detail: record.detail.clone(),
        }
    }
}

async fn advisories(
    State(state): State<SharedState>,
) -> Result<impl axum::response::IntoResponse, (StatusCode, String)> {
    let payload = state.advisories_payload().await.map_err(|error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to read advisories: {error}"),
        )
    })?;
    Ok(([(CACHE_CONTROL.as_str(), "no-store")], Json(payload)))
}

/// Shared OTA state: trusted keys, storage handle, tuning flags, and logger.
struct OtaState {
    trust_store: Option<TrustStore>,
    storage: Option<Arc<StdMutex<Storage>>>,
    /// The package that devices are downloading now, so that a chunk does not
    /// read the whole package from the database.
    sending: StdMutex<Option<Sending>>,
    max_package_bytes: usize,
    chunk_size: usize,
    heartbeat_timeout_ms: i64,
    heartbeat_sweep_ms: u64,
    log: Logger,
    /// Test-only single-shot storage failure for OTA operations.
    #[cfg(test)]
    storage_fault: StdMutex<Option<String>>,
}

/// How long a package stays in memory after the last chunk was read from it.
const SENDING_IDLE: Duration = Duration::from_secs(60);

/// A package held in memory while devices download it.
struct Sending {
    sha256: String,
    bytes: Arc<Vec<u8>>,
    used_at: Instant,
}

impl OtaState {
    /// Returns the bytes of a stored package, from memory if it is the one that
    /// was read last.
    async fn package_bytes(&self, sha256: &str) -> Result<Option<Arc<Vec<u8>>>, String> {
        {
            let mut sending = self.lock_sending();
            if let Some(sending) = sending.as_mut().filter(|held| held.sha256 == sha256) {
                sending.used_at = Instant::now();
                return Ok(Some(Arc::clone(&sending.bytes)));
            }
        }
        let wanted = sha256.to_string();
        let package = self
            .storage_call(move |storage| {
                storage
                    .ota_package(&wanted)
                    .map_err(|error| error.to_string())
            })
            .await?;
        let Some(package) = package else {
            return Ok(None);
        };
        let bytes = Arc::new(package.bytes);
        *self.lock_sending() = Some(Sending {
            sha256: sha256.to_string(),
            bytes: Arc::clone(&bytes),
            used_at: Instant::now(),
        });
        Ok(Some(bytes))
    }

    /// Frees the package in memory once no device has asked for it for a while.
    fn drop_idle_package(&self, now: Instant) {
        let mut sending = self.lock_sending();
        if sending
            .as_ref()
            .is_some_and(|held| now.saturating_duration_since(held.used_at) >= SENDING_IDLE)
        {
            *sending = None;
        }
    }

    fn lock_sending(&self) -> std::sync::MutexGuard<'_, Option<Sending>> {
        self.sending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// OTA is enabled only when both `--db` and `--ota-trusted-keys` are set.
    fn enabled(&self) -> bool {
        self.trust_store.is_some() && self.storage.is_some()
    }

    fn log_line(&self, line: &str) {
        (self.log)(line);
    }

    /// Runs one storage operation on the blocking pool under the shared mutex.
    async fn storage_call<T, F>(&self, f: F) -> Result<T, String>
    where
        T: Send + 'static,
        F: FnOnce(&mut Storage) -> Result<T, String> + Send + 'static,
    {
        #[cfg(test)]
        {
            if let Some(detail) = self
                .storage_fault
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            {
                return Err(detail);
            }
        }
        let Some(storage) = self.storage.as_ref() else {
            return Err("OTA disabled".to_string());
        };
        let storage = Arc::clone(storage);
        match tokio::task::spawn_blocking(move || {
            let mut guard = storage
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            f(&mut guard)
        })
        .await
        {
            Ok(result) => result,
            Err(_) => Err("storage task failed".to_string()),
        }
    }
}

/// `POST /ota/packages` success body (§4.3.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OtaPackagePayload {
    schema: u32,
    sha256: String,
    kind: String,
    target: String,
    version: u32,
    label: String,
    size: u64,
}

/// Error body shared by the OTA HTTP endpoints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct OtaHttpError {
    schema: u32,
    error: &'static str,
    detail: String,
}

/// JSON request on `POST /ota/rollouts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OtaRolloutRequest {
    schema: u32,
    kind: String,
    target: String,
    version: u32,
    sha256: String,
    devices: Vec<String>,
}

/// Validated rollout creation request ready for storage.
struct ValidatedRollout {
    kind: OtaKind,
    target: String,
    version: u32,
    sha256: String,
    devices: Vec<String>,
}

/// Per-device rollout JSON used in rollout replies and `/ota/status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OtaRolloutDevicePayload {
    device_id: String,
    position: u32,
    state: String,
    detail: String,
    updated_at_ms: i64,
}

/// Rollout JSON used in `POST /ota/rollouts` replies and `/ota/status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OtaRolloutPayload {
    id: i64,
    kind: String,
    target: String,
    version: u32,
    sha256: String,
    state: String,
    canary: String,
    created_at_ms: i64,
    updated_at_ms: i64,
    devices: Vec<OtaRolloutDevicePayload>,
}

impl From<&RolloutDevice> for OtaRolloutDevicePayload {
    fn from(device: &RolloutDevice) -> Self {
        Self {
            device_id: device.device_id.clone(),
            position: device.position,
            state: device.state.as_str().to_string(),
            detail: device.detail.clone(),
            updated_at_ms: device.updated_at_ms,
        }
    }
}

impl From<&Rollout> for OtaRolloutPayload {
    fn from(rollout: &Rollout) -> Self {
        Self {
            id: rollout.id,
            kind: rollout.kind.as_str().to_string(),
            target: rollout.target.clone(),
            version: rollout.version,
            sha256: rollout.sha256.clone(),
            state: rollout.state.as_str().to_string(),
            canary: rollout.canary_device.clone(),
            created_at_ms: rollout.created_at_ms,
            updated_at_ms: rollout.updated_at_ms,
            devices: rollout
                .devices
                .iter()
                .map(OtaRolloutDevicePayload::from)
                .collect(),
        }
    }
}

/// Package entry in `GET /ota/status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OtaPackageStatusPayload {
    sha256: String,
    kind: String,
    target: String,
    version: u32,
    label: String,
    size: u64,
}

impl From<&OtaPackageMeta> for OtaPackageStatusPayload {
    fn from(meta: &OtaPackageMeta) -> Self {
        Self {
            sha256: meta.sha256.clone(),
            kind: meta.kind.as_str().to_string(),
            target: meta.target.clone(),
            version: meta.version,
            label: meta.label.clone(),
            size: meta.size,
        }
    }
}

/// Device entry in `GET /ota/status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OtaDeviceStatusPayload {
    device_id: String,
    kind: String,
    target: String,
    installed_version: u32,
    installed_sha256: Option<String>,
    state: String,
    detail: String,
    last_heartbeat_at_ms: i64,
    heartbeat: String,
}

impl From<&OtaDeviceStatus> for OtaDeviceStatusPayload {
    fn from(device: &OtaDeviceStatus) -> Self {
        Self {
            device_id: device.device_id.clone(),
            kind: device.kind.as_str().to_string(),
            target: device.target.clone(),
            installed_version: device.installed_version,
            installed_sha256: device.installed_sha256.clone(),
            state: device.state.as_str().to_string(),
            detail: device.detail.clone(),
            last_heartbeat_at_ms: device.last_heartbeat_at_ms,
            heartbeat: device.heartbeat.as_str().to_string(),
        }
    }
}

/// Body of `GET /ota/status` (§4.3.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OtaStatusPayload {
    schema: u32,
    enabled: bool,
    packages: Vec<OtaPackageStatusPayload>,
    devices: Vec<OtaDeviceStatusPayload>,
    rollouts: Vec<OtaRolloutPayload>,
}

impl OtaStatusPayload {
    fn disabled() -> Self {
        Self {
            schema: OTA_SCHEMA,
            enabled: false,
            packages: Vec::new(),
            devices: Vec::new(),
            rollouts: Vec::new(),
        }
    }

    fn from_status(status: OtaStatus) -> Self {
        Self {
            schema: OTA_SCHEMA,
            enabled: true,
            packages: status
                .packages
                .iter()
                .map(OtaPackageStatusPayload::from)
                .collect(),
            devices: status
                .devices
                .iter()
                .map(OtaDeviceStatusPayload::from)
                .collect(),
            rollouts: status
                .rollouts
                .iter()
                .map(OtaRolloutPayload::from)
                .collect(),
        }
    }
}

/// `op: "heartbeat"` request fields on `bench/gateway/ota`.
#[derive(Debug, Deserialize)]
struct OtaHeartbeatRequest {
    device_id: String,
    kind: String,
    target: String,
    installed_version: u32,
    installed_sha256: Option<String>,
    state: String,
    detail: String,
    /// Absent in heartbeats from agents that predate the field.
    #[serde(default)]
    attempt_sha256: Option<String>,
}

/// `op: "chunk"` request fields on `bench/gateway/ota`.
#[derive(Debug, Deserialize)]
struct OtaChunkRequest {
    sha256: String,
    offset: u64,
}

/// `op: "delivery_ack"` request fields on `bench/gateway/ota`.
#[derive(Debug, Deserialize)]
struct OtaDeliveryAckRequest {
    device_id: String,
    kind: String,
    target: String,
    version: u32,
    sha256: String,
    outcome: String,
    active_version: u32,
    active_sha256: Option<String>,
    detail: String,
}

/// Update offer embedded in an accepted heartbeat reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OtaUpdateOfferPayload {
    sha256: String,
    kind: String,
    target: String,
    version: u32,
    label: String,
    size: u64,
    chunk_size: usize,
}

/// Reply to `op: "heartbeat"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OtaHeartbeatReply {
    schema: u32,
    outcome: String,
    heartbeat: String,
    update: Option<OtaUpdateOfferPayload>,
}

/// Reply to `op: "chunk"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OtaChunkReply {
    schema: u32,
    outcome: String,
    sha256: String,
    offset: u64,
    total_size: u64,
    data: String,
}

/// Reply to an accepted `op: "delivery_ack"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OtaAcceptedReply {
    schema: u32,
    outcome: String,
}

/// `invalid`, `not_found`, or `error` reply on `bench/gateway/ota`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OtaQueryErrorReply {
    schema: u32,
    outcome: String,
    detail: String,
}

/// One JSON reply serialized onto `bench/gateway/ota`.
#[derive(Debug, Serialize)]
#[serde(untagged)]
enum OtaQueryReply {
    Heartbeat(OtaHeartbeatReply),
    Chunk(OtaChunkReply),
    Accepted(OtaAcceptedReply),
    Error(OtaQueryErrorReply),
}

fn ota_query_error(outcome: &str, detail: impl Into<String>) -> OtaQueryReply {
    OtaQueryReply::Error(OtaQueryErrorReply {
        schema: OTA_SCHEMA,
        outcome: outcome.to_string(),
        detail: detail.into(),
    })
}

/// Whether `value` is exactly 64 lowercase hexadecimal characters.
fn is_lower_hex_64(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Lowercase hex SHA-256 of `bytes`.
fn sha256_hex(bytes: &[u8]) -> String {
    encode_hex_slice(&Sha256::digest(bytes))
}

fn ota_kind_from_package(kind: PackageKind) -> Option<OtaKind> {
    match kind {
        PackageKind::PiOs => Some(OtaKind::PiOs),
        PackageKind::Stm32Node => Some(OtaKind::Stm32Node),
        PackageKind::Model => None,
    }
}

/// Loads and validates `--ota-trusted-keys` (JSON 1..=4 keys).
fn read_trust_store(path: &Path) -> Result<TrustStore, String> {
    let bytes = std::fs::read(path).map_err(|error| {
        format!(
            "failed to read OTA trusted keys {}: {error}",
            path.display()
        )
    })?;
    TrustStore::from_json_bytes(&bytes)
        .map_err(|error| format!("invalid OTA trusted keys {}: {error}", path.display()))
}

/// Logs a rollout pause or completion transition (§4.5.3).
fn log_rollout_event(log: &Logger, event: Option<&RolloutEvent>) {
    match event {
        Some(RolloutEvent::Paused {
            rollout_id,
            device_id,
            reason,
            ..
        }) => log(&format!(
            "OTA rollout paused id={rollout_id} device={device_id} reason={}",
            reason.as_str()
        )),
        Some(RolloutEvent::Completed {
            rollout_id,
            version,
        }) => log(&format!(
            "OTA rollout completed id={rollout_id} version={version}"
        )),
        None => {}
    }
}

fn ota_json_response<T: Serialize>(status: StatusCode, body: T) -> Response {
    (status, [(CACHE_CONTROL.as_str(), "no-store")], Json(body)).into_response()
}

fn ota_http_error(status: StatusCode, error: &'static str, detail: impl Into<String>) -> Response {
    ota_json_response(
        status,
        OtaHttpError {
            schema: OTA_SCHEMA,
            error,
            detail: detail.into(),
        },
    )
}

/// Builds the stored-package metadata from a verified package.
fn package_meta_for_upload(package: &Package, bytes: &[u8]) -> Result<OtaPackageMeta, String> {
    let manifest = package.manifest();
    let kind = ota_kind_from_package(manifest.kind()).ok_or_else(|| {
        format!(
            "package kind '{}' is not an OTA rollout package",
            manifest.kind()
        )
    })?;
    let manifest_json = String::from_utf8(package.manifest_bytes().to_vec())
        .map_err(|_| "manifest is not valid UTF-8".to_string())?;
    Ok(OtaPackageMeta {
        sha256: sha256_hex(bytes),
        kind,
        target: manifest.target().to_string(),
        version: manifest.version(),
        label: manifest.label().to_string(),
        size: u64::try_from(bytes.len()).map_err(|_| "package is too large".to_string())?,
        manifest_json,
    })
}

/// `POST /ota/packages`: verifies a raw `NIXYOTA1` body with the trusted keys
/// and stores it by SHA-256.
async fn post_ota_package(
    State(ota): State<SharedOta>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if !ota.enabled() {
        return ota_http_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "ota_disabled",
            OTA_DISABLED_DETAIL,
        );
    }
    let bytes = match body {
        Ok(bytes) => bytes,
        Err(BytesRejection::FailedToBufferBody(FailedToBufferBody::LengthLimitError(_))) => {
            return ota_http_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "too_large",
                format!("package exceeds {} bytes", ota.max_package_bytes),
            );
        }
        Err(other) => {
            return ota_http_error(StatusCode::BAD_REQUEST, "invalid", other.to_string());
        }
    };
    if bytes.len() > ota.max_package_bytes {
        return ota_http_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "too_large",
            format!("package exceeds {} bytes", ota.max_package_bytes),
        );
    }
    let package = match Package::parse_with_limit(&bytes, ota.max_package_bytes) {
        Ok(package) => package,
        Err(error) => return ota_http_error(StatusCode::BAD_REQUEST, "invalid", error.to_string()),
    };
    let Some(trust_store) = ota.trust_store.as_ref() else {
        return ota_http_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "ota_disabled",
            OTA_DISABLED_DETAIL,
        );
    };
    if let Err(error) = package.verify(trust_store) {
        return ota_http_error(StatusCode::BAD_REQUEST, "invalid", error.to_string());
    }
    let meta = match package_meta_for_upload(&package, &bytes) {
        Ok(meta) => meta,
        Err(detail) => return ota_http_error(StatusCode::BAD_REQUEST, "invalid", detail),
    };
    let payload = OtaPackagePayload {
        schema: OTA_SCHEMA,
        sha256: meta.sha256.clone(),
        kind: meta.kind.as_str().to_string(),
        target: meta.target.clone(),
        version: meta.version,
        label: meta.label.clone(),
        size: meta.size,
    };
    let stored_meta = meta.clone();
    let now_ms = now_unix_ms();
    let stored = ota
        .storage_call(move |storage| {
            storage
                .store_ota_package(&stored_meta, &bytes, now_ms)
                .map_err(|error| error.to_string())
        })
        .await;
    match stored {
        Ok(true) => {
            ota.log_line(&format!(
                "OTA package stored sha256={} kind={} target={} version={} label={} size={}",
                meta.sha256, meta.kind, meta.target, meta.version, meta.label, meta.size
            ));
            ota_json_response(StatusCode::CREATED, payload)
        }
        Ok(false) => {
            ota.log_line(&format!("OTA package duplicate sha256={}", meta.sha256));
            ota_json_response(StatusCode::OK, payload)
        }
        Err(detail) => ota_http_error(StatusCode::INTERNAL_SERVER_ERROR, "storage", detail),
    }
}

fn validate_rollout_request(request: OtaRolloutRequest) -> Result<ValidatedRollout, String> {
    if request.schema != OTA_SCHEMA {
        return Err(format!("unsupported schema: {}", request.schema));
    }
    let kind = OtaKind::from_str(&request.kind)?;
    if request.target.is_empty() {
        return Err("target must not be empty".to_string());
    }
    if request.version == 0 {
        return Err("version must be greater than zero".to_string());
    }
    if !is_lower_hex_64(&request.sha256) {
        return Err("sha256 must be 64 lowercase hex characters".to_string());
    }
    Ok(ValidatedRollout {
        kind,
        target: request.target,
        version: request.version,
        sha256: request.sha256,
        devices: request.devices,
    })
}

fn rollout_error_response(error: RolloutError) -> Response {
    match &error {
        RolloutError::Existing(rollout) => {
            ota_json_response(StatusCode::OK, OtaRolloutPayload::from(rollout.as_ref()))
        }
        RolloutError::UnknownPackage(_) => {
            ota_http_error(StatusCode::NOT_FOUND, "unknown_package", error.to_string())
        }
        RolloutError::PackageMismatch { .. } | RolloutError::InvalidDevices(_) => {
            ota_http_error(StatusCode::BAD_REQUEST, "invalid", error.to_string())
        }
        RolloutError::DeviceBusy(_) => {
            ota_http_error(StatusCode::CONFLICT, "device_busy", error.to_string())
        }
        RolloutError::DeviceOffline(_) => {
            ota_http_error(StatusCode::CONFLICT, "device_offline", error.to_string())
        }
        RolloutError::WrongState(_) => {
            ota_http_error(StatusCode::CONFLICT, "wrong_state", error.to_string())
        }
        RolloutError::UnknownRollout(_) => {
            ota_http_error(StatusCode::NOT_FOUND, "unknown_rollout", error.to_string())
        }
        RolloutError::Storage(_) => ota_http_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "storage",
            error.to_string(),
        ),
    }
}

/// `POST /ota/rollouts`: creates a canary-gated rollout or returns an
/// identical in-progress/paused rollout.
async fn post_ota_rollout(
    State(ota): State<SharedOta>,
    payload: Result<Json<OtaRolloutRequest>, JsonRejection>,
) -> Response {
    if !ota.enabled() {
        return ota_http_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "ota_disabled",
            OTA_DISABLED_DETAIL,
        );
    }
    let request = match payload {
        Ok(Json(request)) => request,
        Err(rejection) => {
            return ota_http_error(StatusCode::BAD_REQUEST, "invalid", rejection.body_text());
        }
    };
    let validated = match validate_rollout_request(request) {
        Ok(validated) => validated,
        Err(detail) => return ota_http_error(StatusCode::BAD_REQUEST, "invalid", detail),
    };
    let now_ms = now_unix_ms();
    let result = ota
        .storage_call(move |storage| {
            Ok(storage.create_ota_rollout(
                validated.kind,
                &validated.target,
                validated.version,
                &validated.sha256,
                &validated.devices,
                now_ms,
            ))
        })
        .await;
    match result {
        Err(detail) => ota_http_error(StatusCode::INTERNAL_SERVER_ERROR, "storage", detail),
        Ok(Ok(rollout)) => {
            ota.log_line(&format!(
                "OTA rollout created id={} version={} sha256={} devices={} canary={}",
                rollout.id,
                rollout.version,
                rollout.sha256,
                rollout.devices.len(),
                rollout.canary_device
            ));
            ota_json_response(StatusCode::CREATED, OtaRolloutPayload::from(&rollout))
        }
        Ok(Err(error)) => rollout_error_response(error),
    }
}

/// `POST /ota/rollouts/{id}/resume`: continues a paused rollout.
async fn resume_ota_rollout(State(ota): State<SharedOta>, UrlPath(id): UrlPath<i64>) -> Response {
    change_ota_rollout(&ota, "resumed", move |storage| {
        storage.resume_ota_rollout(id, now_unix_ms())
    })
    .await
}

/// `POST /ota/rollouts/{id}/cancel`: ends a rollout that has not completed.
async fn cancel_ota_rollout(State(ota): State<SharedOta>, UrlPath(id): UrlPath<i64>) -> Response {
    change_ota_rollout(&ota, "cancelled", move |storage| {
        storage.cancel_ota_rollout(id, now_unix_ms())
    })
    .await
}

/// Runs one change to an existing rollout and returns the rollout.
async fn change_ota_rollout(
    ota: &OtaState,
    done: &str,
    change: impl FnOnce(&mut Storage) -> Result<Rollout, RolloutError> + Send + 'static,
) -> Response {
    if !ota.enabled() {
        return ota_http_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "ota_disabled",
            OTA_DISABLED_DETAIL,
        );
    }
    match ota.storage_call(move |storage| Ok(change(storage))).await {
        Err(detail) => ota_http_error(StatusCode::INTERNAL_SERVER_ERROR, "storage", detail),
        Ok(Ok(rollout)) => {
            ota.log_line(&format!("OTA rollout {done} id={}", rollout.id));
            ota_json_response(StatusCode::OK, OtaRolloutPayload::from(&rollout))
        }
        Ok(Err(error)) => rollout_error_response(error),
    }
}

/// Builds the `/ota/status` snapshot for `now_ms` (or the disabled shape).
async fn build_ota_status(ota: &OtaState, now_ms: i64) -> Result<OtaStatusPayload, String> {
    if !ota.enabled() {
        return Ok(OtaStatusPayload::disabled());
    }
    let timeout_ms = ota.heartbeat_timeout_ms;
    let status = ota
        .storage_call(move |storage| {
            storage
                .ota_status(now_ms, timeout_ms)
                .map_err(|error| error.to_string())
        })
        .await?;
    Ok(OtaStatusPayload::from_status(status))
}

/// `GET /ota/status`: packages, devices with heartbeat health, and rollouts.
async fn get_ota_status(State(ota): State<SharedOta>) -> Response {
    match build_ota_status(&ota, now_unix_ms()).await {
        Ok(payload) => ota_json_response(StatusCode::OK, payload),
        Err(detail) => ota_http_error(StatusCode::INTERNAL_SERVER_ERROR, "storage", detail),
    }
}

/// Loopback OTA HTTP routes; `DefaultBodyLimit` caps package uploads.
fn ota_router(ota: SharedOta) -> Router {
    let max_package_bytes = ota.max_package_bytes;
    Router::new()
        .route(
            "/ota/packages",
            post(post_ota_package).layer(DefaultBodyLimit::max(max_package_bytes)),
        )
        .route("/ota/rollouts", post(post_ota_rollout))
        .route("/ota/rollouts/{id}/resume", post(resume_ota_rollout))
        .route("/ota/rollouts/{id}/cancel", post(cancel_ota_rollout))
        .route("/ota/status", get(get_ota_status))
        .with_state(ota)
}

fn build_heartbeat_report(request: OtaHeartbeatRequest) -> Result<HeartbeatReport, String> {
    if request.device_id.is_empty() {
        return Err("device_id must not be empty".to_string());
    }
    let kind = OtaKind::from_str(&request.kind)?;
    if request.target.is_empty() {
        return Err("target must not be empty".to_string());
    }
    if let Some(sha256) = &request.installed_sha256
        && !is_lower_hex_64(sha256)
    {
        return Err("installed_sha256 must be 64 lowercase hex characters".to_string());
    }
    if let Some(sha256) = &request.attempt_sha256
        && !is_lower_hex_64(sha256)
    {
        return Err("attempt_sha256 must be 64 lowercase hex characters".to_string());
    }
    let state = DeviceState::from_str(&request.state)?;
    Ok(HeartbeatReport {
        device_id: request.device_id,
        kind,
        target: request.target,
        installed_version: request.installed_version,
        installed_sha256: request.installed_sha256,
        state,
        detail: request.detail,
        attempt_sha256: request.attempt_sha256,
    })
}

async fn handle_ota_heartbeat(ota: &OtaState, value: serde_json::Value) -> OtaQueryReply {
    let request: OtaHeartbeatRequest = match serde_json::from_value(value) {
        Ok(request) => request,
        Err(error) => return ota_query_error("invalid", format!("invalid heartbeat: {error}")),
    };
    let report = match build_heartbeat_report(request) {
        Ok(report) => report,
        Err(detail) => return ota_query_error("invalid", detail),
    };
    let device_id = report.device_id.clone();
    let installed_version = report.installed_version;
    let state = report.state.as_str();
    let now_ms = now_unix_ms();
    let stored = ota
        .storage_call(move |storage| {
            storage
                .record_ota_heartbeat(&report, now_ms)
                .map_err(|error| error.to_string())
        })
        .await;
    let result = match stored {
        Ok(result) => result,
        Err(detail) => return ota_query_error("error", detail),
    };
    ota.log_line(&format!(
        "OTA heartbeat device={device_id} version={installed_version} state={state}"
    ));
    if result.recovered {
        ota.log_line(&format!("OTA heartbeat recovered device={device_id}"));
    }
    log_rollout_event(&ota.log, result.rollout_event.as_ref());
    let update = result.update.map(|offer| OtaUpdateOfferPayload {
        sha256: offer.sha256,
        kind: offer.kind.as_str().to_string(),
        target: offer.target,
        version: offer.version,
        label: offer.label,
        size: offer.size,
        chunk_size: ota.chunk_size,
    });
    if let Some(offer) = &update {
        ota.log_line(&format!(
            "OTA update offered device={device_id} version={} sha256={}",
            offer.version, offer.sha256
        ));
    }
    OtaQueryReply::Heartbeat(OtaHeartbeatReply {
        schema: OTA_SCHEMA,
        outcome: "accepted".to_string(),
        heartbeat: "online".to_string(),
        update,
    })
}

async fn handle_ota_chunk(ota: &OtaState, value: serde_json::Value) -> OtaQueryReply {
    let request: OtaChunkRequest = match serde_json::from_value(value) {
        Ok(request) => request,
        Err(error) => return ota_query_error("invalid", format!("invalid chunk: {error}")),
    };
    if !is_lower_hex_64(&request.sha256) {
        return ota_query_error("invalid", "sha256 must be 64 lowercase hex characters");
    }
    let package = match ota.package_bytes(&request.sha256).await {
        Ok(Some(package)) => package,
        Ok(None) => {
            return ota_query_error("not_found", format!("unknown package {}", request.sha256));
        }
        Err(detail) => return ota_query_error("error", detail),
    };
    let Ok(total_size) = u64::try_from(package.len()) else {
        return ota_query_error("error", "package size overflow");
    };
    if request.offset >= total_size {
        return ota_query_error(
            "invalid",
            format!(
                "offset {} is out of range for package of {total_size} bytes",
                request.offset
            ),
        );
    }
    let Ok(start) = usize::try_from(request.offset) else {
        return ota_query_error("invalid", "offset is out of range");
    };
    let end = start.saturating_add(ota.chunk_size).min(package.len());
    let Some(slice) = package.get(start..end) else {
        return ota_query_error("error", "chunk range is out of bounds");
    };
    OtaQueryReply::Chunk(OtaChunkReply {
        schema: OTA_SCHEMA,
        outcome: "chunk".to_string(),
        sha256: request.sha256,
        offset: request.offset,
        total_size,
        data: BASE64_STANDARD.encode(slice),
    })
}

fn build_delivery_ack(request: OtaDeliveryAckRequest) -> Result<DeliveryAck, String> {
    if request.device_id.is_empty() {
        return Err("device_id must not be empty".to_string());
    }
    let kind = OtaKind::from_str(&request.kind)?;
    if request.target.is_empty() {
        return Err("target must not be empty".to_string());
    }
    if request.version == 0 {
        return Err("version must be greater than zero".to_string());
    }
    if !is_lower_hex_64(&request.sha256) {
        return Err("sha256 must be 64 lowercase hex characters".to_string());
    }
    let outcome = DeliveryOutcome::from_str(&request.outcome)?;
    if let Some(sha256) = &request.active_sha256
        && !is_lower_hex_64(sha256)
    {
        return Err("active_sha256 must be 64 lowercase hex characters".to_string());
    }
    Ok(DeliveryAck {
        device_id: request.device_id,
        kind,
        target: request.target,
        version: request.version,
        sha256: request.sha256,
        outcome,
        active_version: request.active_version,
        active_sha256: request.active_sha256,
        detail: request.detail,
    })
}

async fn handle_ota_delivery_ack(ota: &OtaState, value: serde_json::Value) -> OtaQueryReply {
    let request: OtaDeliveryAckRequest = match serde_json::from_value(value) {
        Ok(request) => request,
        Err(error) => return ota_query_error("invalid", format!("invalid delivery_ack: {error}")),
    };
    let ack = match build_delivery_ack(request) {
        Ok(ack) => ack,
        Err(detail) => return ota_query_error("invalid", detail),
    };
    let device_id = ack.device_id.clone();
    let version = ack.version;
    let outcome = ack.outcome.as_str();
    let now_ms = now_unix_ms();
    let stored = ota
        .storage_call(move |storage| {
            storage
                .record_ota_delivery_ack(&ack, now_ms)
                .map_err(|error| error.to_string())
        })
        .await;
    let event = match stored {
        Ok(event) => event,
        Err(detail) => return ota_query_error("error", detail),
    };
    ota.log_line(&format!(
        "OTA delivery ack device={device_id} version={version} outcome={outcome}"
    ));
    log_rollout_event(&ota.log, event.as_ref());
    OtaQueryReply::Accepted(OtaAcceptedReply {
        schema: OTA_SCHEMA,
        outcome: "accepted".to_string(),
    })
}

/// Processes one `bench/gateway/ota` payload, committing before returning.
async fn handle_ota_query(ota: &OtaState, payload: &[u8]) -> OtaQueryReply {
    if !ota.enabled() {
        return ota_query_error("error", "ota_disabled");
    }
    let value: serde_json::Value = match serde_json::from_slice(payload) {
        Ok(value) => value,
        Err(error) => return ota_query_error("invalid", format!("invalid json: {error}")),
    };
    let schema = value.get("schema").and_then(serde_json::Value::as_u64);
    if schema != Some(u64::from(OTA_SCHEMA)) {
        let detail = match schema {
            Some(schema) => format!("unsupported schema: {schema}"),
            None => "missing schema".to_string(),
        };
        return ota_query_error("invalid", detail);
    }
    let Some(op) = value
        .get("op")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
    else {
        return ota_query_error("invalid", "missing op");
    };
    match op.as_str() {
        "heartbeat" => handle_ota_heartbeat(ota, value).await,
        "chunk" => handle_ota_chunk(ota, value).await,
        "delivery_ack" => handle_ota_delivery_ack(ota, value).await,
        other => ota_query_error("invalid", format!("unknown op {other:?}")),
    }
}

async fn process_ota_query(ota: &OtaState, payload: &[u8]) -> Vec<u8> {
    let reply = handle_ota_query(ota, payload).await;
    serde_json::to_vec(&reply).unwrap_or_else(|_| {
        b"{\"schema\":1,\"outcome\":\"error\",\"detail\":\"reply encoding failed\"}".to_vec()
    })
}

/// Serves `bench/gateway/ota` queries when OTA is enabled; otherwise stays
/// pending without declaring the queryable.
async fn serve_ota_queries(
    session: &zenoh::Session,
    ota: SharedOta,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if !ota.enabled() {
        return std::future::pending::<Result<(), Box<dyn Error + Send + Sync>>>().await;
    }
    let queryable = session.declare_queryable(GATEWAY_OTA_KEY).await?;
    loop {
        let query = queryable.recv_async().await?;
        let payload: Vec<u8> = query
            .payload()
            .map(|bytes| bytes.to_bytes().into_owned())
            .unwrap_or_default();
        let bytes = process_ota_query(&ota, &payload).await;
        if let Err(error) = query.reply(GATEWAY_OTA_KEY, bytes).await {
            ota.log_line(&format!("Failed to send OTA reply: {error}"));
        }
    }
}

/// Status before and after one heartbeat sweep, plus newly stale device ids.
struct SweepOutcome {
    newly_stale: Vec<String>,
    before: OtaStatus,
    after: OtaStatus,
}

/// Marks stale heartbeats and pauses affected rollouts, logging transitions.
async fn sweep_once(ota: &OtaState, now_ms: i64) {
    if !ota.enabled() {
        return;
    }
    let timeout_ms = ota.heartbeat_timeout_ms;
    let outcome = ota
        .storage_call(move |storage| {
            let before = storage
                .ota_status(now_ms, timeout_ms)
                .map_err(|error| error.to_string())?;
            let newly_stale = storage
                .sweep_stale_heartbeats(now_ms, timeout_ms)
                .map_err(|error| error.to_string())?;
            let after = storage
                .ota_status(now_ms, timeout_ms)
                .map_err(|error| error.to_string())?;
            Ok(SweepOutcome {
                newly_stale,
                before,
                after,
            })
        })
        .await;
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(detail) => {
            ota.log_line(&format!("OTA heartbeat sweep failed: {detail}"));
            return;
        }
    };
    log_newly_stale(ota, &outcome, now_ms);
    log_sweep_paused(ota, &outcome);
}

fn log_newly_stale(ota: &OtaState, outcome: &SweepOutcome, now_ms: i64) {
    for device_id in &outcome.newly_stale {
        let age_ms = outcome
            .after
            .devices
            .iter()
            .find(|device| device.device_id == *device_id)
            .map_or(0, |device| {
                now_ms.saturating_sub(device.last_heartbeat_at_ms)
            });
        ota.log_line(&format!(
            "OTA heartbeat stale device={device_id} age_ms={age_ms}"
        ));
    }
}

fn log_sweep_paused(ota: &OtaState, outcome: &SweepOutcome) {
    for rollout in &outcome.before.rollouts {
        if rollout.state != RolloutState::InProgress {
            continue;
        }
        let Some(after) = outcome
            .after
            .rollouts
            .iter()
            .find(|candidate| candidate.id == rollout.id)
        else {
            continue;
        };
        if after.state != RolloutState::Paused {
            continue;
        }
        let device_id = after
            .devices
            .iter()
            .find(|device| device.detail == "heartbeat_stale")
            .map_or_else(
                || rollout.canary_device.clone(),
                |device| device.device_id.clone(),
            );
        ota.log_line(&format!(
            "OTA rollout paused id={} device={device_id} reason=heartbeat_stale",
            rollout.id
        ));
    }
}

/// Runs the heartbeat sweep task every `--heartbeat-sweep-ms`.
async fn sweep_heartbeats(ota: SharedOta) {
    if !ota.enabled() {
        std::future::pending::<()>().await;
    }
    let interval = Duration::from_millis(ota.heartbeat_sweep_ms.max(1));
    let mut ticks = tokio::time::interval(interval);
    loop {
        ticks.tick().await;
        sweep_once(&ota, now_unix_ms()).await;
        ota.drop_idle_package(Instant::now());
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Config {
    addr: SocketAddr,
    db_path: Option<PathBuf>,
    drop_first_ack: bool,
    /// Descriptions of the nodes to watch for faults.
    devices: Vec<PathBuf>,
    ota_trusted_keys: Option<PathBuf>,
    ota_max_package_bytes: usize,
    chunk_size: usize,
    heartbeat_timeout_ms: u64,
    heartbeat_sweep_ms: u64,
    /// Signed `model` package path; `None` disables advisory inference.
    advisory_model_package: Option<PathBuf>,
    /// When set, only this node is scored and emitted (§4.6.2).
    advisory_canary_node: Option<[u8; 16]>,
    /// SQLite `readings` table cap (`--readings-max-rows`).
    readings_max_rows: u64,
    /// SQLite `advisories` table cap (`--advisories-max-rows`).
    advisories_max_rows: u64,
}

impl Config {
    /// OTA requires both `--db` and `--ota-trusted-keys`.
    fn ota_enabled(&self) -> bool {
        self.db_path.is_some() && self.ota_trusted_keys.is_some()
    }
}

/// Environment fallbacks read by [`parse_config_with_env`].
#[derive(Debug, Default, PartialEq, Eq)]
struct ConfigEnv {
    db_path: Option<String>,
    readings_max_rows: Option<String>,
    advisories_max_rows: Option<String>,
}

impl ConfigEnv {
    /// Reads the `NIXY_*` environment variables from the process.
    fn from_process() -> Self {
        Self {
            db_path: std::env::var(DB_PATH_ENV).ok(),
            readings_max_rows: std::env::var(READINGS_MAX_ROWS_ENV).ok(),
            advisories_max_rows: std::env::var(ADVISORIES_MAX_ROWS_ENV).ok(),
        }
    }
}

/// Flag values collected while walking the command line.
struct ConfigBuilder {
    addr: Option<SocketAddr>,
    db_path: Option<PathBuf>,
    drop_first_ack: bool,
    devices: Vec<PathBuf>,
    ota_trusted_keys: Option<PathBuf>,
    ota_max_package_bytes: usize,
    chunk_size: usize,
    heartbeat_timeout_ms: u64,
    heartbeat_sweep_ms: u64,
    advisory_model_package: Option<PathBuf>,
    advisory_canary_node: Option<[u8; 16]>,
    readings_max_rows: Option<u64>,
    advisories_max_rows: Option<u64>,
}

impl Default for ConfigBuilder {
    fn default() -> Self {
        Self {
            addr: None,
            db_path: None,
            drop_first_ack: false,
            devices: Vec::new(),
            ota_trusted_keys: None,
            ota_max_package_bytes: DEFAULT_OTA_MAX_PACKAGE_BYTES,
            chunk_size: DEFAULT_CHUNK_SIZE,
            heartbeat_timeout_ms: DEFAULT_HEARTBEAT_TIMEOUT_MS,
            heartbeat_sweep_ms: DEFAULT_HEARTBEAT_SWEEP_MS,
            advisory_model_package: None,
            advisory_canary_node: None,
            readings_max_rows: None,
            advisories_max_rows: None,
        }
    }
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

fn flag_value(flag: &str, value: Option<String>) -> Result<String, String> {
    value.ok_or_else(|| format!("{flag} requires a value"))
}

/// Reads a required non-empty path flag value.
fn path_value(flag: &str, value: Option<String>, what: &str) -> Result<PathBuf, String> {
    let value = value.ok_or_else(|| format!("{flag} requires {what}"))?;
    if value.is_empty() {
        return Err(format!("{flag} requires a non-empty {what}"));
    }
    Ok(PathBuf::from(value))
}

/// Parses exactly 32 lowercase hex characters into a 16-byte node ID.
fn parse_node_hex(flag: &str, value: &str) -> Result<[u8; 16], String> {
    let valid = value.len() == 32
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    if !valid {
        return Err(format!("{flag} must be 32 lowercase hex characters"));
    }
    let mut node = [0u8; 16];
    for (index, byte) in node.iter_mut().enumerate() {
        let pair = &value[index * 2..index * 2 + 2];
        *byte = u8::from_str_radix(pair, 16)
            .map_err(|error| format!("invalid {flag} value {value:?}: {error}"))?;
    }
    Ok(node)
}

fn positive_usize(flag: &str, value: &str) -> Result<usize, String> {
    let parsed = value
        .parse::<usize>()
        .map_err(|error| format!("invalid {flag} value {value:?}: {error}"))?;
    if parsed == 0 {
        return Err(format!("{flag} must be greater than zero"));
    }
    Ok(parsed)
}

fn positive_u64(flag: &str, value: &str) -> Result<u64, String> {
    let parsed = value
        .parse::<u64>()
        .map_err(|error| format!("invalid {flag} value {value:?}: {error}"))?;
    if parsed == 0 {
        return Err(format!("{flag} must be greater than zero"));
    }
    Ok(parsed)
}

fn chunk_size_value(value: &str) -> Result<usize, String> {
    let parsed = value
        .parse::<usize>()
        .map_err(|error| format!("invalid {CHUNK_SIZE_FLAG} value {value:?}: {error}"))?;
    if !(MIN_CHUNK_SIZE..=MAX_CHUNK_SIZE).contains(&parsed) {
        return Err(format!(
            "{CHUNK_SIZE_FLAG} must be between {MIN_CHUNK_SIZE} and {MAX_CHUNK_SIZE}, got {parsed}"
        ));
    }
    Ok(parsed)
}

/// Parses one command-line argument into `builder`.
fn parse_flag(
    builder: &mut ConfigBuilder,
    arg: &str,
    args: &mut impl Iterator<Item = String>,
) -> Result<(), String> {
    match arg {
        DB_FLAG => {
            builder.db_path = Some(path_value(DB_FLAG, args.next(), "database path")?);
        }
        DEVICE_FLAG => {
            let value = args
                .next()
                .filter(|value| !value.is_empty())
                .ok_or_else(|| format!("{DEVICE_FLAG} requires a device description path"))?;
            builder.devices.push(PathBuf::from(value));
        }
        DROP_FIRST_ACK_FLAG => builder.drop_first_ack = true,
        OTA_TRUSTED_KEYS_FLAG => {
            builder.ota_trusted_keys =
                Some(path_value(OTA_TRUSTED_KEYS_FLAG, args.next(), "path")?);
        }
        OTA_MAX_PACKAGE_BYTES_FLAG => {
            let value = flag_value(OTA_MAX_PACKAGE_BYTES_FLAG, args.next())?;
            builder.ota_max_package_bytes = positive_usize(OTA_MAX_PACKAGE_BYTES_FLAG, &value)?;
        }
        CHUNK_SIZE_FLAG => {
            let value = flag_value(CHUNK_SIZE_FLAG, args.next())?;
            builder.chunk_size = chunk_size_value(&value)?;
        }
        HEARTBEAT_TIMEOUT_MS_FLAG => {
            let value = flag_value(HEARTBEAT_TIMEOUT_MS_FLAG, args.next())?;
            builder.heartbeat_timeout_ms = positive_u64(HEARTBEAT_TIMEOUT_MS_FLAG, &value)?;
        }
        HEARTBEAT_SWEEP_MS_FLAG => {
            let value = flag_value(HEARTBEAT_SWEEP_MS_FLAG, args.next())?;
            builder.heartbeat_sweep_ms = positive_u64(HEARTBEAT_SWEEP_MS_FLAG, &value)?;
        }
        ADVISORY_MODEL_PACKAGE_FLAG => {
            builder.advisory_model_package = Some(path_value(
                ADVISORY_MODEL_PACKAGE_FLAG,
                args.next(),
                "path",
            )?);
        }
        ADVISORY_CANARY_NODE_FLAG => {
            let value = flag_value(ADVISORY_CANARY_NODE_FLAG, args.next())?;
            builder.advisory_canary_node = Some(parse_node_hex(ADVISORY_CANARY_NODE_FLAG, &value)?);
        }
        READINGS_MAX_ROWS_FLAG => {
            let value = flag_value(READINGS_MAX_ROWS_FLAG, args.next())?;
            builder.readings_max_rows = Some(positive_u64(READINGS_MAX_ROWS_FLAG, &value)?);
        }
        ADVISORIES_MAX_ROWS_FLAG => {
            let value = flag_value(ADVISORIES_MAX_ROWS_FLAG, args.next())?;
            builder.advisories_max_rows = Some(positive_u64(ADVISORIES_MAX_ROWS_FLAG, &value)?);
        }
        _ if arg.starts_with('-') => {
            return Err(format!("unknown fleet-server option: {arg}"));
        }
        _ if builder.addr.is_some() => {
            return Err(format!("unexpected fleet-server argument: {arg}"));
        }
        _ => {
            builder.addr = Some(
                arg.parse::<SocketAddr>()
                    .map_err(|error| format!("invalid bind address {arg:?}: {error}"))?,
            );
        }
    }
    Ok(())
}

/// Reads an optional numeric environment fallback, rejecting invalid or zero
/// values and ignoring empty ones.
fn env_value_u64(name: &str, value: Option<&str>, default: u64) -> Result<u64, String> {
    match value.filter(|value| !value.is_empty()) {
        Some(value) => positive_u64(name, value),
        None => Ok(default),
    }
}

/// Parses flags with explicit environment fallbacks (§4.6.2).
fn parse_config_with_env(
    args: impl IntoIterator<Item = String>,
    env: &ConfigEnv,
) -> Result<Config, String> {
    let mut builder = ConfigBuilder::default();
    let mut args = normalize_args(args).into_iter();
    while let Some(arg) = args.next() {
        parse_flag(&mut builder, &arg, &mut args)?;
    }
    if builder.advisory_canary_node.is_some() && builder.advisory_model_package.is_none() {
        return Err(format!(
            "{ADVISORY_CANARY_NODE_FLAG} requires {ADVISORY_MODEL_PACKAGE_FLAG}"
        ));
    }
    let db_path = builder.db_path.or_else(|| {
        env.db_path
            .clone()
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
    });
    let readings_max_rows = match builder.readings_max_rows {
        Some(value) => value,
        None => env_value_u64(
            READINGS_MAX_ROWS_ENV,
            env.readings_max_rows.as_deref(),
            DEFAULT_READINGS_MAX_ROWS,
        )?,
    };
    let advisories_max_rows = match builder.advisories_max_rows {
        Some(value) => value,
        None => env_value_u64(
            ADVISORIES_MAX_ROWS_ENV,
            env.advisories_max_rows.as_deref(),
            DEFAULT_ADVISORIES_MAX_ROWS,
        )?,
    };
    let addr = match builder.addr {
        Some(addr) => addr,
        None => DEFAULT_ADDR
            .parse()
            .map_err(|error| format!("invalid default bind address {DEFAULT_ADDR:?}: {error}"))?,
    };
    Ok(Config {
        addr,
        db_path,
        drop_first_ack: builder.drop_first_ack,
        devices: builder.devices,
        ota_trusted_keys: builder.ota_trusted_keys,
        ota_max_package_bytes: builder.ota_max_package_bytes,
        chunk_size: builder.chunk_size,
        heartbeat_timeout_ms: builder.heartbeat_timeout_ms,
        heartbeat_sweep_ms: builder.heartbeat_sweep_ms,
        advisory_model_package: builder.advisory_model_package,
        advisory_canary_node: builder.advisory_canary_node,
        readings_max_rows,
        advisories_max_rows,
    })
}

#[cfg(test)]
fn parse_config(
    args: impl IntoIterator<Item = String>,
    env_db_path: Option<String>,
) -> Result<Config, String> {
    let env = ConfigEnv {
        db_path: env_db_path,
        ..ConfigEnv::default()
    };
    parse_config_with_env(args, &env)
}

/// Verifies the signed `model` package with `--ota-trusted-keys`, parses
/// `model.json`/`model-eval.json` with `crates/inference`, enforces the eval
/// gate and hash/id/version consistency, and logs the loaded model (§4.6.2).
fn load_advisory_model(
    package_path: &Path,
    trust_store: Option<&TrustStore>,
    canary_node: Option<[u8; 16]>,
    log: &Logger,
) -> Result<AdvisoryState, String> {
    let Some(trust_store) = trust_store else {
        return Err(format!(
            "missing_trusted_keys: {ADVISORY_MODEL_PACKAGE_FLAG} requires {OTA_TRUSTED_KEYS_FLAG}"
        ));
    };
    let bytes = std::fs::read(package_path).map_err(|error| {
        format!(
            "read: failed to read model package {}: {error}",
            package_path.display()
        )
    })?;
    let package = Package::parse_with_limit(&bytes, DEFAULT_OTA_MAX_PACKAGE_BYTES)
        .map_err(|error| format!("parse: {error}"))?;
    package
        .verify_for(trust_store, PackageKind::Model, ADVISORY_MODEL_TARGET)
        .map_err(|error| format!("verify: {error}"))?;
    let (model_bytes, eval_bytes) = package
        .model_files()
        .map_err(|error| format!("payload: {error}"))?;
    let model =
        ModelArtifact::from_json_bytes(model_bytes).map_err(|error| format!("model: {error}"))?;
    let eval =
        EvaluationReport::from_json_bytes(eval_bytes).map_err(|error| format!("eval: {error}"))?;
    let model_sha256 = sha256_hex(model_bytes);
    eval.validate_for_model(&model, &model_sha256)
        .map_err(|error| format!("eval: {error}"))?;
    let Manifest::Model(manifest) = package.manifest() else {
        return Err("manifest: package is not a model manifest".to_string());
    };
    if manifest.schema != ADVISORY_SCHEMA {
        return Err(format!("manifest: unsupported schema {}", manifest.schema));
    }
    if manifest.model_id != model.model_id {
        return Err(format!(
            "manifest: model_id mismatch manifest={} model={}",
            manifest.model_id, model.model_id
        ));
    }
    if manifest.version != model.model_version {
        return Err(format!(
            "manifest: version mismatch manifest={} model={}",
            manifest.version, model.model_version
        ));
    }
    if manifest.algorithm != model.algorithm {
        return Err(format!(
            "manifest: algorithm mismatch manifest={} model={}",
            manifest.algorithm, model.algorithm
        ));
    }
    if manifest.target != ADVISORY_MODEL_TARGET {
        return Err(format!(
            "wrong_target: expected '{ADVISORY_MODEL_TARGET}', got '{}'",
            manifest.target
        ));
    }
    let model_id = model.model_id.clone();
    let model_version = model.model_version;
    let algorithm = model.algorithm.clone();
    let engine = InferenceEngine::new(model).map_err(|error| format!("engine: {error}"))?;
    log(&format!(
        "Advisory model loaded id={model_id} version={model_version} sha256={model_sha256} algorithm={algorithm} target={ADVISORY_MODEL_TARGET}"
    ));
    if let Some(node) = canary_node {
        log(&format!("Advisory canary scope node={}", encode_hex(&node)));
    }
    Ok(AdvisoryState::new(
        LoadedAdvisory {
            model_id,
            model_version,
            model_sha256,
            algorithm,
            engine,
        },
        canary_node,
    ))
}

/// Reads the device descriptions of the nodes to watch.
fn read_watches(devices: &[PathBuf]) -> Result<Vec<Watch>, String> {
    let mut watches: Vec<Watch> = Vec::with_capacity(devices.len());
    for path in devices {
        let device = Device::read(path).map_err(|error| error.to_string())?;
        let watch = Watch::new(&device)?;
        if watches.iter().any(|known| known.node() == watch.node()) {
            return Err(format!(
                "{}: node {} is already watched",
                path.display(),
                device.node_id
            ));
        }
        watches.push(watch);
    }
    Ok(watches)
}

#[tokio::main(worker_threads = 1)]
async fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    let config = parse_config_with_env(std::env::args().skip(1), &ConfigEnv::from_process())?;
    let addr = config.addr;
    if !addr.ip().is_loopback() {
        return Err("the bench HTTP API must bind to a loopback address".into());
    }
    // Resolve the dashboard assets before touching the network or Zenoh so a
    // missing directory fails startup immediately with the resolved path.
    let dashboard_dir = resolve_dashboard_dir()?;
    let watches = read_watches(&config.devices)?;
    let log: Logger = Arc::new(|line: &str| eprintln!("{line}"));
    let trust_store = match config.ota_trusted_keys.as_deref() {
        Some(path) => match read_trust_store(path) {
            Ok(store) => Some(store),
            Err(error) => {
                if config.advisory_model_package.is_some() {
                    eprintln!("Advisory model rejected detail=trusted_keys: {error}");
                }
                return Err(error.into());
            }
        },
        None => None,
    };
    let advisory = match config.advisory_model_package.as_deref() {
        Some(path) => match load_advisory_model(
            path,
            trust_store.as_ref(),
            config.advisory_canary_node,
            &log,
        ) {
            Ok(advisory) => Some(advisory),
            Err(detail) => {
                eprintln!("Advisory model rejected detail={detail}");
                return Err(format!("advisory model rejected: {detail}").into());
            }
        },
        None => None,
    };
    let ota_enabled = config.ota_enabled();
    let state = match config.db_path {
        Some(path) => FleetState::sqlite(Storage::open(&path)?, config.drop_first_ack),
        None => FleetState::memory(config.drop_first_ack),
    };
    let state = state
        .watch(watches, now_unix_ms())?
        .with_caps(config.readings_max_rows, config.advisories_max_rows)
        .with_advisory(advisory);
    let state = Arc::new(state);
    let ota = Arc::new(OtaState {
        trust_store: if ota_enabled { trust_store } else { None },
        storage: if ota_enabled { state.storage() } else { None },
        sending: StdMutex::new(None),
        max_package_bytes: config.ota_max_package_bytes,
        chunk_size: config.chunk_size,
        heartbeat_timeout_ms: i64::try_from(config.heartbeat_timeout_ms).unwrap_or(i64::MAX),
        heartbeat_sweep_ms: config.heartbeat_sweep_ms,
        log: Arc::clone(&log),
        #[cfg(test)]
        storage_fault: StdMutex::new(None),
    });
    let listener = TcpListener::bind(addr).await?;
    let session = zenoh::open(zenoh::Config::from_env()?).await?;
    let config_publisher = session.declare_publisher(CONFIG_KEY).await?;
    let config = ConfigState::load(
        ConfigPublisher::Zenoh(config_publisher),
        state.storage(),
        Arc::clone(&state.settings),
        Arc::clone(&log),
    )?;
    let config = Arc::new(Mutex::new(config));
    let readings_app = Router::new()
        .route("/readings", get(readings))
        .route("/faults", get(faults))
        .route("/advisories", get(advisories))
        .with_state(Arc::clone(&state));
    let config_app = Router::new()
        .route("/config", get(configs).post(post_config))
        .route("/config/desired", get(configs_desired))
        .with_state(Arc::clone(&config));
    let app = Router::new()
        .merge(readings_app)
        .merge(config_app)
        .merge(ota_router(Arc::clone(&ota)))
        .fallback_service(ServeDir::new(dashboard_dir))
        .layer(axum::middleware::from_fn(local_web::require_local));
    eprintln!("Fleet HTTP API listening on {}", listener.local_addr()?);

    tokio::select! {
        result = serve_queries(&session, Arc::clone(&state), &log) => result,
        result = ingest_applied(&session, Arc::clone(&config), Arc::clone(&state), &log) => result,
        result = serve_config_queries(&session, Arc::clone(&config), &log) => result,
        result = serve_ota_queries(&session, Arc::clone(&ota)) => result,
        () = watch_silence(Arc::clone(&state), &log) => Ok(()),
        () = watch_settings(Arc::clone(&config)) => Ok(()),
        () = sweep_heartbeats(Arc::clone(&ota)) => Ok(()),
        result = async { axum::serve(listener, app).await } => Ok(result?),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use node_faults::RecordNumber;
    use wire_protocol::{RecordId, VERSION_V2, WireError, decode_v2};

    #[test]
    fn preview_fixture_uses_fleet_history_readings() {
        #[derive(serde::Deserialize)]
        struct Fixture {
            telemetry: Vec<Reading>,
        }
        let axum::Json(fixture) = axum::Json::<Fixture>::from_bytes(include_bytes!(
            "../../../examples/live-preview/demo.json"
        ))
        .unwrap();
        assert!(fixture.telemetry.len() > 1);
        let mut history = MemoryHistory::default();
        for reading in fixture.telemetry {
            assert!(history.insert(reading), "duplicate preview reading");
        }
    }

    fn sample(record_byte: u8, temperature_centi_c: i16) -> Reading {
        Reading {
            node: NodeId([1; 16]),
            record: RecordId([record_byte; 16]),
            temperature_centi_c,
        }
    }

    fn batch_frame(readings: &[Reading]) -> Vec<u8> {
        let mut payload = Vec::new();
        let mut buffer = [0u8; 64];
        for reading in readings {
            payload.extend_from_slice(
                encode(&Message::Telemetry(*reading), &mut buffer)
                    .expect("telemetry fits in 64 bytes"),
            );
        }
        payload
    }

    fn telemetry_frame(reading: Reading) -> Vec<u8> {
        batch_frame(&[reading])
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

    fn expected_ack(readings: &[Reading]) -> Message {
        let records: Vec<RecordId> = readings.iter().map(|reading| reading.record).collect();
        Message::Ack(Ack {
            node: readings
                .first()
                .expect("a telemetry batch carries at least one reading")
                .node,
            records: AckRecords::from_slice(&records).expect("batch fits in one ack"),
        })
    }

    #[tokio::test]
    async fn telemetry_becomes_stale_without_new_readings_and_recovers_on_receipt() {
        let state = FleetState::memory(false);
        let (log, _lines) = recording_logger();
        let start = Instant::now();
        assert_eq!(state.telemetry_status(start), "waiting");
        state.note_received(start);
        assert_eq!(
            state.telemetry_status(start + Duration::from_millis(4_999)),
            "live"
        );
        assert_eq!(
            state.telemetry_status(start + Duration::from_secs(5)),
            "stale"
        );

        let reading = sample(2, 2000);
        let reply = handle_telemetry_query(&state, &telemetry_frame(reading), None, &log).await;
        assert!(matches!(reply, QueryReply::Ack(_)));
        assert_eq!(state.telemetry_status(Instant::now()), "live");
        assert_eq!(state.recent_readings().await.unwrap(), vec![reading]);
    }

    #[test]
    fn repeated_node_and_record_pair_is_stored_once() {
        let mut history = MemoryHistory::default();
        let reading = sample(2, 2000);
        assert!(history.insert(reading));
        assert!(!history.insert(reading));
        assert_eq!(history.readings.len(), 1);
        assert_eq!(history.readings.back(), Some(&reading));
    }

    #[test]
    fn distinct_record_ids_from_the_same_node_are_both_stored() {
        let mut history = MemoryHistory::default();
        let first = sample(2, 2000);
        let second = sample(3, 2001);
        assert!(history.insert(first));
        assert!(history.insert(second));
        assert_eq!(history.readings.len(), 2);
        assert_eq!(history.readings.front(), Some(&first));
        assert_eq!(history.readings.back(), Some(&second));
    }

    #[tokio::test]
    async fn duplicate_does_not_make_a_stale_history_live() {
        let state = FleetState::memory(false);
        let (log, _lines) = recording_logger();
        let frame = telemetry_frame(sample(2, 2000));
        let reply = handle_telemetry_query(&state, &frame, None, &log).await;
        assert!(matches!(reply, QueryReply::Ack(_)));

        let stale_at = Instant::now();
        let old = stale_at
            .checked_sub(Duration::from_secs(10))
            .expect("monotonic clock is older than ten seconds");
        state.note_received(old);
        assert_eq!(state.telemetry_status(stale_at), "stale");

        let reply = handle_telemetry_query(&state, &frame, None, &log).await;
        assert!(matches!(reply, QueryReply::Ack(_)));
        assert_eq!(state.telemetry_status(stale_at), "stale");
        assert_eq!(state.recent_readings().await.unwrap().len(), 1);
    }

    #[test]
    fn seen_pairs_are_pruned_with_the_retained_history() {
        let mut history = MemoryHistory::default();
        for record_byte in 1..=u8::try_from(HISTORY_LIMIT).unwrap() {
            assert!(history.insert(sample(record_byte, 2000)));
        }
        assert_eq!(history.readings.len(), HISTORY_LIMIT);
        assert_eq!(history.seen.len(), HISTORY_LIMIT);
        let oldest = sample(1, 2000);
        assert!(history.insert(sample(0, 2000)));
        assert_eq!(history.readings.len(), HISTORY_LIMIT);
        assert_eq!(history.seen.len(), HISTORY_LIMIT);
        assert!(!history.seen.contains(&(oldest.node.0, oldest.record.0)));
        assert_eq!(history.readings.front(), Some(&sample(2, 2000)));
    }

    #[test]
    fn ack_encoding_is_v2_single_record_35_bytes() {
        let reading = sample(2, 2000);
        let encoded = encode_ack(&[reading]).expect("a single reading encodes");
        assert_eq!(encoded.len(), 35);
        assert_eq!(encoded[0], VERSION_V2);
        assert_eq!(decode_v2(&encoded).unwrap(), expected_ack(&[reading]));
        assert_eq!(
            decode(&encoded),
            Err(WireError::UnsupportedVersion(VERSION_V2))
        );
    }

    #[test]
    fn ack_encoding_reports_invalid_batches_instead_of_panicking() {
        assert!(encode_ack(&[]).is_err());
        let too_many: Vec<Reading> = (0..=u8::try_from(MAX_ACK_RECORDS).unwrap())
            .map(|byte| sample(byte, 2000))
            .collect();
        assert!(encode_ack(&too_many).is_err());
        assert_eq!(
            dropped_ack_line(&[]),
            "Bench fault: dropped ack for an empty batch"
        );
    }

    #[tokio::test]
    async fn join_storage_turns_a_panicked_task_into_a_storage_error() {
        let task = tokio::task::spawn_blocking(|| -> Result<(), StorageError> {
            panic!("simulated storage task panic");
        });
        let error = join_storage(task)
            .await
            .expect_err("a panicked task is reported as an error");
        assert!(matches!(error, StorageError::TaskFailed { .. }));
        assert!(error.to_string().starts_with("storage task failed: "));
    }

    #[tokio::test]
    async fn query_handler_commits_before_acking() {
        let dir = tempfile::tempdir().unwrap();
        let state = FleetState::sqlite(Storage::open(dir.path().join("fleet.db")).unwrap(), false);
        let (log, lines) = recording_logger();
        let reading = sample(2, 2000);

        assert!(state.recent_readings().await.unwrap().is_empty());
        let reply = handle_telemetry_query(&state, &telemetry_frame(reading), None, &log).await;
        let QueryReply::Ack(bytes) = reply else {
            panic!("expected ack reply, got {reply:?}");
        };

        // The row is already committed by the time the ack bytes exist.
        assert_eq!(state.recent_readings().await.unwrap(), vec![reading]);
        assert_eq!(decode_v2(&bytes).unwrap(), expected_ack(&[reading]));
        let lines = lines.lock().unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!(
            lines[0],
            format!("Committed node={} record={} outcome=new", hex(1), hex(2))
        );
    }

    #[tokio::test]
    async fn query_handler_rejects_invalid_and_non_telemetry_payloads() {
        let state = FleetState::memory(false);
        let (log, lines) = recording_logger();

        assert_eq!(
            handle_telemetry_query(&state, b"not a frame", None, &log).await,
            QueryReply::InvalidTelemetry
        );
        let mut buffer = [0u8; 64];
        let config = ReportingConfig {
            node: NodeId([1; 16]),
            revision: NonZeroU32::new(1).unwrap(),
            interval_ms: NonZeroU32::new(250).unwrap(),
        };
        let frame = encode(&Message::DesiredConfig(config), &mut buffer)
            .unwrap()
            .to_vec();
        assert_eq!(
            handle_telemetry_query(&state, &frame, None, &log).await,
            QueryReply::InvalidTelemetry
        );
        assert_eq!(
            handle_telemetry_query(&state, b"", None, &log).await,
            QueryReply::InvalidTelemetry
        );
        let reading = sample(2, 2000);
        let mut trailing = telemetry_frame(reading);
        trailing.extend_from_slice(b"garbage");
        assert_eq!(
            handle_telemetry_query(&state, &trailing, None, &log).await,
            QueryReply::InvalidTelemetry
        );
        let frame_bytes = telemetry_frame(reading);
        assert_eq!(
            handle_telemetry_query(&state, &frame_bytes[..frame_bytes.len() - 1], None, &log).await,
            QueryReply::InvalidTelemetry
        );
        let ack_frame = encode_ack(&[reading]).expect("a single reading encodes");
        assert_eq!(
            handle_telemetry_query(&state, &ack_frame, None, &log).await,
            QueryReply::InvalidTelemetry
        );
        assert!(state.recent_readings().await.unwrap().is_empty());
        assert!(lines.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn query_handler_commits_many_frames_and_acks_all_record_ids_once() {
        let dir = tempfile::tempdir().unwrap();
        let state = FleetState::sqlite(Storage::open(dir.path().join("fleet.db")).unwrap(), false);
        let (log, lines) = recording_logger();
        let readings = [sample(2, 2000), sample(3, 2001), sample(4, 2002)];

        let reply = handle_telemetry_query(&state, &batch_frame(&readings), None, &log).await;
        let QueryReply::Ack(bytes) = reply else {
            panic!("expected ack reply, got {reply:?}");
        };
        assert_eq!(bytes.len(), 1 + 1 + 16 + 1 + readings.len() * 16);
        assert_eq!(decode_v2(&bytes).unwrap(), expected_ack(&readings));
        assert_eq!(state.recent_readings().await.unwrap(), readings);

        let lines = lines.lock().unwrap();
        assert_eq!(lines.len(), readings.len());
        for (line, reading) in lines.iter().zip(&readings) {
            assert_eq!(
                line,
                &format!(
                    "Committed node={} record={} outcome=new",
                    hex(1),
                    hex(reading.record.0[0])
                )
            );
        }
    }

    #[tokio::test]
    async fn sixteen_frame_batch_commits_all_and_acks_sixteen_record_ids() {
        let state = FleetState::memory(false);
        let (log, lines) = recording_logger();
        let readings: Vec<Reading> = (1..=16u8).map(|byte| sample(byte, 2000)).collect();

        let reply = handle_telemetry_query(&state, &batch_frame(&readings), None, &log).await;
        let QueryReply::Ack(bytes) = reply else {
            panic!("expected ack reply, got {reply:?}");
        };
        assert_eq!(bytes.len(), ACK_FRAME_MAX_LEN);
        assert_eq!(decode_v2(&bytes).unwrap(), expected_ack(&readings));
        assert_eq!(state.recent_readings().await.unwrap(), readings);
        assert_eq!(lines.lock().unwrap().len(), MAX_ACK_RECORDS);
    }

    #[tokio::test]
    async fn seventeen_frame_batch_is_rejected_without_committing() {
        let state = FleetState::memory(false);
        let (log, lines) = recording_logger();
        let readings: Vec<Reading> = (1..=17u8).map(|byte| sample(byte, 2000)).collect();

        assert_eq!(
            handle_telemetry_query(&state, &batch_frame(&readings), None, &log).await,
            QueryReply::InvalidTelemetry
        );
        assert!(state.recent_readings().await.unwrap().is_empty());
        assert!(lines.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn mixed_node_batch_is_rejected_without_committing() {
        let state = FleetState::memory(false);
        let (log, lines) = recording_logger();
        let first = sample(2, 2000);
        let other = Reading {
            node: NodeId([2; 16]),
            record: RecordId([3; 16]),
            temperature_centi_c: 2001,
        };

        assert_eq!(
            handle_telemetry_query(&state, &batch_frame(&[first, other]), None, &log).await,
            QueryReply::InvalidTelemetry
        );
        assert!(state.recent_readings().await.unwrap().is_empty());
        assert!(lines.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn duplicate_batch_is_acked_with_all_record_ids_and_does_not_refresh_freshness() {
        let dir = tempfile::tempdir().unwrap();
        let state = FleetState::sqlite(Storage::open(dir.path().join("fleet.db")).unwrap(), false);
        let (log, lines) = recording_logger();
        let readings = [sample(2, 2000), sample(3, 2001)];
        let payload = batch_frame(&readings);

        let first = handle_telemetry_query(&state, &payload, None, &log).await;
        assert!(matches!(first, QueryReply::Ack(_)));

        let stale_at = Instant::now();
        let old = stale_at
            .checked_sub(Duration::from_secs(10))
            .expect("monotonic clock is older than ten seconds");
        state.note_received(old);

        let duplicate = handle_telemetry_query(&state, &payload, None, &log).await;
        let QueryReply::Ack(bytes) = duplicate else {
            panic!("expected ack reply, got {duplicate:?}");
        };
        assert_eq!(decode_v2(&bytes).unwrap(), expected_ack(&readings));
        assert_eq!(state.recent_readings().await.unwrap(), readings);
        assert_eq!(*state.last_received.lock().unwrap(), Some(old));
        assert_eq!(state.telemetry_status(stale_at), "stale");

        let lines = lines.lock().unwrap();
        assert_eq!(lines.len(), 4);
        assert_eq!(
            lines[0],
            format!("Committed node={} record={} outcome=new", hex(1), hex(2))
        );
        assert_eq!(
            lines[1],
            format!("Committed node={} record={} outcome=new", hex(1), hex(3))
        );
        assert_eq!(
            lines[2],
            format!(
                "Committed node={} record={} outcome=duplicate",
                hex(1),
                hex(2)
            )
        );
        assert_eq!(
            lines[3],
            format!(
                "Committed node={} record={} outcome=duplicate",
                hex(1),
                hex(3)
            )
        );
    }

    #[tokio::test]
    async fn storage_error_on_later_batch_record_acks_none_and_retry_deduplicates() {
        let dir = tempfile::tempdir().unwrap();
        let state = FleetState::sqlite(Storage::open(dir.path().join("fleet.db")).unwrap(), false);
        let (log, lines) = recording_logger();
        let readings = [sample(2, 2000), sample(3, 2001)];
        let payload = batch_frame(&readings);
        *state.ingest_fault.lock().unwrap() = Some(IngestFault {
            ok_ingests: 1,
            ingests: 0,
            error: StorageError::MissingParent {
                path: dir.path().join("missing").join("fleet.db"),
                parent: dir.path().join("missing"),
            },
        });

        assert_eq!(
            handle_telemetry_query(&state, &payload, None, &log).await,
            QueryReply::StorageError
        );
        // The first record is durable, the second was never committed, and no
        // acknowledgment exists for either.
        assert_eq!(state.recent_readings().await.unwrap(), vec![readings[0]]);

        let reply = handle_telemetry_query(&state, &payload, None, &log).await;
        let QueryReply::Ack(bytes) = reply else {
            panic!("expected ack reply after the retry, got {reply:?}");
        };
        assert_eq!(decode_v2(&bytes).unwrap(), expected_ack(&readings));
        assert_eq!(state.recent_readings().await.unwrap(), readings);

        let lines = lines.lock().unwrap();
        assert_eq!(lines.len(), 4);
        assert_eq!(
            lines[0],
            format!("Committed node={} record={} outcome=new", hex(1), hex(2))
        );
        assert!(
            lines[1].starts_with("Storage ingest failed: "),
            "line was: {}",
            lines[1]
        );
        assert_eq!(
            lines[2],
            format!(
                "Committed node={} record={} outcome=duplicate",
                hex(1),
                hex(2)
            )
        );
        assert_eq!(
            lines[3],
            format!("Committed node={} record={} outcome=new", hex(1), hex(3))
        );
    }

    #[tokio::test]
    async fn drop_first_ack_drops_whole_batch_and_logs_multi_record_fault_line() {
        let state = FleetState::memory(true);
        let (log, lines) = recording_logger();
        let readings = [sample(2, 2000), sample(3, 2001), sample(4, 2002)];
        let payload = batch_frame(&readings);

        assert_eq!(
            handle_telemetry_query(&state, &payload, None, &log).await,
            QueryReply::DropAck
        );
        assert_eq!(state.recent_readings().await.unwrap(), readings);

        let reply = handle_telemetry_query(&state, &payload, None, &log).await;
        let QueryReply::Ack(bytes) = reply else {
            panic!("expected ack reply, got {reply:?}");
        };
        assert_eq!(decode_v2(&bytes).unwrap(), expected_ack(&readings));

        let lines = lines.lock().unwrap();
        assert_eq!(lines.len(), 7);
        for (line, record_byte) in lines[..3].iter().zip([2u8, 3, 4]) {
            assert_eq!(
                line,
                &format!(
                    "Committed node={} record={} outcome=new",
                    hex(1),
                    hex(record_byte)
                )
            );
        }
        assert_eq!(
            lines[3],
            format!("Bench fault: dropped ack node={} records=3", hex(1))
        );
        for (line, record_byte) in lines[4..].iter().zip([2u8, 3, 4]) {
            assert_eq!(
                line,
                &format!(
                    "Committed node={} record={} outcome=duplicate",
                    hex(1),
                    hex(record_byte)
                )
            );
        }
    }

    #[tokio::test]
    async fn duplicate_returns_ack_with_one_row_and_no_freshness_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let state = FleetState::sqlite(Storage::open(dir.path().join("fleet.db")).unwrap(), false);
        let (log, lines) = recording_logger();
        let reading = sample(2, 2000);
        let frame = telemetry_frame(reading);

        let first = handle_telemetry_query(&state, &frame, None, &log).await;
        assert!(matches!(first, QueryReply::Ack(_)));

        let stale_at = Instant::now();
        let old = stale_at
            .checked_sub(Duration::from_secs(10))
            .expect("monotonic clock is older than ten seconds");
        state.note_received(old);

        let duplicate = handle_telemetry_query(&state, &frame, None, &log).await;
        let QueryReply::Ack(bytes) = duplicate else {
            panic!("expected ack reply, got {duplicate:?}");
        };
        assert_eq!(decode_v2(&bytes).unwrap(), expected_ack(&[reading]));
        assert_eq!(state.recent_readings().await.unwrap(), vec![reading]);
        assert_eq!(*state.last_received.lock().unwrap(), Some(old));
        assert_eq!(state.telemetry_status(stale_at), "stale");

        let lines = lines.lock().unwrap();
        assert_eq!(lines.len(), 2);
        assert_eq!(
            lines[0],
            format!("Committed node={} record={} outcome=new", hex(1), hex(2))
        );
        assert_eq!(
            lines[1],
            format!(
                "Committed node={} record={} outcome=duplicate",
                hex(1),
                hex(2)
            )
        );
    }

    #[tokio::test]
    async fn drop_first_ack_drops_exactly_first_committed_ack_and_logs_fault() {
        let dir = tempfile::tempdir().unwrap();
        let state = FleetState::sqlite(Storage::open(dir.path().join("fleet.db")).unwrap(), true);
        let (log, lines) = recording_logger();
        let first = sample(2, 2000);
        let second = sample(3, 2001);

        assert_eq!(
            handle_telemetry_query(&state, &telemetry_frame(first), None, &log).await,
            QueryReply::DropAck
        );
        // The first record is committed even though its ack is dropped.
        assert_eq!(state.recent_readings().await.unwrap(), vec![first]);

        let reply = handle_telemetry_query(&state, &telemetry_frame(second), None, &log).await;
        assert!(matches!(reply, QueryReply::Ack(_)));
        assert_eq!(state.recent_readings().await.unwrap(), vec![first, second]);

        let lines = lines.lock().unwrap();
        assert_eq!(lines.len(), 3);
        assert_eq!(
            lines[0],
            format!("Committed node={} record={} outcome=new", hex(1), hex(2))
        );
        assert_eq!(
            lines[1],
            format!("Bench fault: dropped ack node={} record={}", hex(1), hex(2))
        );
        assert_eq!(
            lines[2],
            format!("Committed node={} record={} outcome=new", hex(1), hex(3))
        );
    }

    #[tokio::test]
    async fn drop_first_ack_is_off_by_default() {
        let state = FleetState::memory(false);
        let (log, lines) = recording_logger();
        let reply =
            handle_telemetry_query(&state, &telemetry_frame(sample(2, 2000)), None, &log).await;
        assert!(matches!(reply, QueryReply::Ack(_)));
        assert!(
            lines
                .lock()
                .unwrap()
                .iter()
                .all(|line| !line.starts_with("Bench fault"))
        );
    }

    #[tokio::test]
    async fn sqlite_backend_restart_keeps_readings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fleet.db");
        let first = sample(2, 2000);
        let second = sample(3, 2001);
        {
            let state = FleetState::sqlite(Storage::open(&path).unwrap(), false);
            let (log, _lines) = recording_logger();
            for reading in [first, second] {
                let reply =
                    handle_telemetry_query(&state, &telemetry_frame(reading), None, &log).await;
                assert!(matches!(reply, QueryReply::Ack(_)));
            }
        }

        let reopened = FleetState::sqlite(Storage::open(&path).unwrap(), false);
        assert_eq!(
            reopened.recent_readings().await.unwrap(),
            vec![first, second]
        );
        assert_eq!(reopened.telemetry_status(Instant::now()), "waiting");
    }

    #[tokio::test]
    async fn memory_backend_keeps_the_128_reading_window() {
        let state = FleetState::memory(false);
        let (log, _lines) = recording_logger();
        for record_byte in 1..=u8::try_from(HISTORY_LIMIT + 1).unwrap() {
            let reading = sample(record_byte, 2000);
            let reply = handle_telemetry_query(&state, &telemetry_frame(reading), None, &log).await;
            assert!(matches!(reply, QueryReply::Ack(_)));
        }
        let readings = state.recent_readings().await.unwrap();
        assert_eq!(readings.len(), HISTORY_LIMIT);
        assert_eq!(readings.first(), Some(&sample(2, 2000)));
        assert_eq!(
            readings.last(),
            Some(&sample(u8::try_from(HISTORY_LIMIT + 1).unwrap(), 2000))
        );
    }

    #[tokio::test]
    async fn readings_response_keeps_json_shape_and_headers() {
        use axum::response::IntoResponse;

        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(FleetState::sqlite(
            Storage::open(dir.path().join("fleet.db")).unwrap(),
            false,
        ));
        let (log, _lines) = recording_logger();
        let reading = sample(2, 2000);
        let reply = handle_telemetry_query(&state, &telemetry_frame(reading), None, &log).await;
        assert!(matches!(reply, QueryReply::Ack(_)));

        let response = readings(State(Arc::clone(&state)))
            .await
            .unwrap()
            .into_response();
        assert_eq!(
            response.headers()[CACHE_CONTROL].to_str().unwrap(),
            "no-store"
        );
        assert_eq!(
            response.headers()["x-telemetry-status"].to_str().unwrap(),
            "live"
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let axum::Json(parsed) = axum::Json::<Vec<Reading>>::from_bytes(&body).unwrap();
        assert_eq!(parsed, vec![reading]);
    }

    #[test]
    fn received_times_must_match_the_batch() {
        let times: Vec<u8> = [5_i64, 6].iter().flat_map(|t| t.to_be_bytes()).collect();
        assert_eq!(decode_received_at(Some(&times), 2), [5, 6]);
        for (attachment, count) in [(None, 2), (Some(&times[..]), 3), (Some(&times[..15]), 1)] {
            let fallback = decode_received_at(attachment, count);
            assert_eq!(fallback.len(), count);
            assert!(fallback.iter().all(|time| *time > 1_000_000));
        }
    }

    fn device_path() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../devices/stm32-bme280/device.yaml")
    }

    /// The reference device's reading `sequence`, received at that second.
    async fn send(state: &FleetState, sequence: u64, value: i16, log: &Logger) -> QueryReply {
        let reading = Reading {
            node: NodeId([2; 16]),
            record: RecordId(u128::from(sequence).to_be_bytes()),
            temperature_centi_c: value,
        };
        let received_at = (sequence as i64 * 1000).to_be_bytes();
        handle_telemetry_query(state, &telemetry_frame(reading), Some(&received_at), log).await
    }

    async fn fault_kinds(state: &FleetState) -> Vec<&'static str> {
        let faults = state.recent_faults().await.expect("faults are readable");
        faults.iter().map(|fault| fault.kind.name()).collect()
    }

    #[tokio::test]
    async fn faults_are_stored_once_across_restarts_and_retries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fleet.db");
        let (log, _) = recording_logger();
        let open = || {
            FleetState::sqlite(Storage::open(&path).unwrap(), false)
                .watch(read_watches(&[device_path()]).unwrap(), now_unix_ms())
                .unwrap()
        };
        {
            let state = open();
            for sequence in [1, 2, 4] {
                send(&state, sequence, 2250, &log).await;
            }
            send(&state, 4, 2250, &log).await;
            assert_eq!(fault_kinds(&state).await, ["dropped"]);
        }

        let state = open();
        *state.ingest_fault.lock().unwrap() = Some(IngestFault {
            ok_ingests: 0,
            ingests: 0,
            error: StorageError::MissingParent {
                path: PathBuf::new(),
                parent: PathBuf::new(),
            },
        });
        assert_eq!(
            send(&state, 5, 9000, &log).await,
            QueryReply::StorageError,
            "the first attempt fails"
        );
        send(&state, 5, 9000, &log).await;
        assert_eq!(fault_kinds(&state).await, ["dropped", "out_of_range"]);
    }

    #[tokio::test]
    async fn silence_is_recorded_once_and_only_for_watched_nodes() {
        let (log, lines) = recording_logger();
        let state = FleetState::memory(false)
            .watch(read_watches(&[device_path()]).unwrap(), 0)
            .unwrap();
        handle_telemetry_query(&state, &telemetry_frame(sample(1, 9000)), None, &log).await;
        let later = now_unix_ms() + 60_000;
        state.check_silence(later, &log).await.unwrap();
        assert!(fault_kinds(&state).await.is_empty());

        send(&state, 1, 2250, &log).await;
        state.check_silence(later, &log).await.unwrap();
        state.check_silence(later + 1000, &log).await.unwrap();
        assert_eq!(fault_kinds(&state).await, ["silent"]);
        let logged = lines.lock().unwrap().join("\n");
        assert_eq!(logged.matches("Detected fault silent-").count(), 1);
    }

    #[test]
    fn devices_come_from_repeated_flags_and_name_distinct_nodes() {
        let args = ["--device", "a.yaml", "--device", "b.yaml"].map(str::to_owned);
        let config = parse_config(args, None).unwrap();
        assert_eq!(config.devices, ["a.yaml", "b.yaml"].map(PathBuf::from));
        assert!(parse_config(["--device".to_owned()], None).is_err());
        let error = read_watches(&[device_path(), device_path()]).unwrap_err();
        assert!(error.contains("already watched"), "{error}");
    }

    #[test]
    fn positional_bind_address_still_parses_without_db_configuration() {
        let config = parse_config(["127.0.0.1:9090".to_string()], None).unwrap();
        assert_eq!(config.addr, "127.0.0.1:9090".parse().unwrap());
        assert_eq!(config.db_path, None);
        assert!(!config.drop_first_ack);

        let default = parse_config(Vec::new(), None).unwrap();
        assert_eq!(default.addr, "127.0.0.1:8080".parse().unwrap());
        assert_eq!(default.db_path, None);
        assert!(!default.drop_first_ack);
    }

    #[test]
    fn db_path_comes_from_flag_or_environment_with_flag_precedence() {
        let from_env = parse_config(Vec::new(), Some("/tmp/env-fleet.db".into())).unwrap();
        assert_eq!(from_env.db_path, Some(PathBuf::from("/tmp/env-fleet.db")));

        let from_flag = parse_config(
            [
                "--db".to_string(),
                "/tmp/flag-fleet.db".to_string(),
                "127.0.0.1:0".to_string(),
            ],
            Some("/tmp/env-fleet.db".into()),
        )
        .unwrap();
        assert_eq!(from_flag.addr, "127.0.0.1:0".parse().unwrap());
        assert_eq!(from_flag.db_path, Some(PathBuf::from("/tmp/flag-fleet.db")));

        let inline = parse_config(["--db=/tmp/inline.db".to_string()], None).unwrap();
        assert_eq!(inline.db_path, Some(PathBuf::from("/tmp/inline.db")));

        let empty_env = parse_config(Vec::new(), Some(String::new())).unwrap();
        assert_eq!(empty_env.db_path, None);

        assert!(parse_config(["--db".to_string()], None).is_err());
        assert!(parse_config(["--db=".to_string()], None).is_err());
        assert!(parse_config(["--db".to_string(), String::new()], None).is_err());
    }

    #[test]
    fn unknown_and_removed_flags_are_rejected() {
        let error = parse_config(["--bogus".to_string()], None).unwrap_err();
        assert!(
            error.contains("unknown fleet-server option: --bogus"),
            "error was: {error}"
        );

        let error = parse_config(
            ["--history-file".to_string(), "/tmp/history.log".to_string()],
            None,
        )
        .unwrap_err();
        assert!(
            error.contains("unknown fleet-server option: --history-file"),
            "error was: {error}"
        );
    }

    #[test]
    fn drop_first_ack_flag_parses_with_db_path() {
        let config = parse_config(
            [
                "--drop-first-ack".to_string(),
                "--db".to_string(),
                "/tmp/fleet.db".to_string(),
            ],
            None,
        )
        .unwrap();
        assert!(config.drop_first_ack);
        assert_eq!(config.db_path, Some(PathBuf::from("/tmp/fleet.db")));
    }

    #[test]
    fn config_payload_rejects_zero_revision_or_interval() {
        let node = [1; 16];
        let zero_revision = ConfigPayload {
            node,
            revision: 0,
            interval_ms: 250,
        };
        assert!(zero_revision.into_reporting_config().is_err());
        let zero_interval = ConfigPayload {
            node,
            revision: 1,
            interval_ms: 0,
        };
        assert!(zero_interval.into_reporting_config().is_err());
        let valid = ConfigPayload {
            node,
            revision: 2,
            interval_ms: 250,
        }
        .into_reporting_config()
        .unwrap();
        assert_eq!(valid.node, NodeId(node));
        assert_eq!(valid.revision.get(), 2);
        assert_eq!(valid.interval_ms.get(), 250);
        assert_eq!(
            ConfigPayload::from(valid),
            ConfigPayload {
                node,
                revision: 2,
                interval_ms: 250
            }
        );
    }

    fn recording_publisher() -> (ConfigPublisher, Arc<StdMutex<Vec<Vec<u8>>>>) {
        let published = Arc::new(StdMutex::new(Vec::new()));
        (
            ConfigPublisher::Recording(Arc::clone(&published)),
            published,
        )
    }

    fn memory_config_state(log: Logger) -> (SharedConfig, Arc<StdMutex<Vec<Vec<u8>>>>) {
        let (publisher, published) = recording_publisher();
        let state = ConfigState::load(publisher, None, Arc::default(), log)
            .expect("memory config state loads");
        (Arc::new(Mutex::new(state)), published)
    }

    fn sqlite_config_state(
        path: &Path,
        log: Logger,
    ) -> (SharedConfig, Arc<StdMutex<Vec<Vec<u8>>>>) {
        let storage = Arc::new(StdMutex::new(Storage::open(path).expect("storage opens")));
        let (publisher, published) = recording_publisher();
        let state = ConfigState::load(publisher, Some(storage), Arc::default(), log)
            .expect("sqlite config state loads");
        (Arc::new(Mutex::new(state)), published)
    }

    fn config_payload(node_byte: u8, revision: u32, interval_ms: u32) -> ConfigPayload {
        ConfigPayload {
            node: [node_byte; 16],
            revision,
            interval_ms,
        }
    }

    fn reporting(node_byte: u8, revision: u32, interval_ms: u32) -> ReportingConfig {
        ReportingConfig {
            node: NodeId([node_byte; 16]),
            revision: NonZeroU32::new(revision).expect("revision is positive"),
            interval_ms: NonZeroU32::new(interval_ms).expect("interval is positive"),
        }
    }

    async fn response_body(response: axum::response::Response) -> (Option<String>, String) {
        let cache_control = response
            .headers()
            .get(CACHE_CONTROL)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("response body is readable");
        (
            cache_control,
            String::from_utf8(body.to_vec()).expect("response body is utf-8"),
        )
    }

    #[tokio::test]
    async fn post_config_accepts_newer_revision_and_publishes_desired_config() {
        use axum::response::IntoResponse;

        let (log, lines) = recording_logger();
        let (config, published) = memory_config_state(log);
        let payload = config_payload(1, 2, 200);

        let axum::Json(returned) = post_config(State(Arc::clone(&config)), Json(payload))
            .await
            .expect("a new revision is accepted");
        assert_eq!(returned, payload);

        {
            let published = published.lock().unwrap();
            assert_eq!(published.len(), 1);
            assert_eq!(
                decode(&published[0]).unwrap(),
                Message::DesiredConfig(reporting(1, 2, 200))
            );
        }
        assert!(lines.lock().unwrap().is_empty());

        let (cache_control, desired_body) = response_body(
            configs_desired(State(Arc::clone(&config)))
                .await
                .into_response(),
        )
        .await;
        assert_eq!(cache_control.as_deref(), Some("no-store"));
        assert_eq!(
            desired_body,
            r#"[{"node":[1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1],"revision":2,"interval_ms":200}]"#
        );
        let (cache_control, applied_body) =
            response_body(configs(State(Arc::clone(&config))).await.into_response()).await;
        assert_eq!(cache_control.as_deref(), Some("no-store"));
        assert_eq!(applied_body, "[]");
    }

    #[tokio::test]
    async fn stale_post_config_returns_current_desired_and_never_publishes() {
        let (log, lines) = recording_logger();
        let (config, published) = memory_config_state(log);
        let fresh = config_payload(1, 2, 200);
        let axum::Json(accepted) = post_config(State(Arc::clone(&config)), Json(fresh))
            .await
            .expect("a new revision is accepted");
        assert_eq!(accepted, fresh);

        for stale in [config_payload(1, 1, 5_000), config_payload(1, 2, 100)] {
            let axum::Json(current) = post_config(State(Arc::clone(&config)), Json(stale))
                .await
                .expect("a stale revision still returns 200");
            assert_eq!(current, fresh);
        }
        assert_eq!(published.lock().unwrap().len(), 1);
        let lines = lines.lock().unwrap();
        assert_eq!(lines.len(), 2);
        assert_eq!(
            lines[0],
            format!(
                "Ignored stale desired config node={} revision=1 current=2",
                hex(1)
            )
        );
        assert_eq!(
            lines[1],
            format!(
                "Ignored stale desired config node={} revision=2 current=2",
                hex(1)
            )
        );
    }

    #[tokio::test]
    async fn stale_post_config_returns_applied_when_no_desired_exists() {
        let (log, lines) = recording_logger();
        let (config, published) = memory_config_state(Arc::clone(&log));
        let fleet = FleetState::memory(false);
        {
            let mut state = config.lock().await;
            assert!(
                handle_applied_config(&mut state, &fleet, reporting(1, 4, 500), &log)
                    .await
                    .unwrap()
            );
        }

        let axum::Json(current) =
            post_config(State(Arc::clone(&config)), Json(config_payload(1, 3, 250)))
                .await
                .expect("a stale revision still returns 200");
        assert_eq!(current, config_payload(1, 4, 500));
        assert!(published.lock().unwrap().is_empty());
        assert_eq!(
            lines.lock().unwrap().last().unwrap(),
            &format!(
                "Ignored stale desired config node={} revision=3 current=4",
                hex(1)
            )
        );
    }

    #[tokio::test]
    async fn stale_post_config_prefers_desired_over_a_newer_applied_snapshot() {
        let (log, lines) = recording_logger();
        let (config, published) = memory_config_state(Arc::clone(&log));
        let fleet = FleetState::memory(false);
        let axum::Json(accepted) =
            post_config(State(Arc::clone(&config)), Json(config_payload(1, 5, 200)))
                .await
                .expect("revision 5 is accepted");
        assert_eq!(accepted, config_payload(1, 5, 200));
        {
            let mut state = config.lock().await;
            handle_applied_config(&mut state, &fleet, reporting(1, 6, 300), &log)
                .await
                .unwrap();
        }

        let axum::Json(current) =
            post_config(State(Arc::clone(&config)), Json(config_payload(1, 4, 250)))
                .await
                .expect("a stale revision still returns 200");
        assert_eq!(current, config_payload(1, 5, 200));
        assert_eq!(published.lock().unwrap().len(), 1);
        assert_eq!(
            lines.lock().unwrap().last().unwrap(),
            &format!(
                "Ignored stale desired config node={} revision=4 current=6",
                hex(1)
            )
        );
    }

    #[tokio::test]
    async fn applied_config_ingest_logs_outcome_and_updates_applied_state() {
        use axum::response::IntoResponse;

        let (log, lines) = recording_logger();
        let (config, published) = memory_config_state(Arc::clone(&log));
        let fleet = FleetState::memory(false);

        let mut state = config.lock().await;
        assert!(
            handle_applied_config(&mut state, &fleet, reporting(1, 2, 200), &log)
                .await
                .unwrap()
        );
        assert!(
            !handle_applied_config(&mut state, &fleet, reporting(1, 2, 200), &log)
                .await
                .unwrap()
        );
        assert!(
            !handle_applied_config(&mut state, &fleet, reporting(1, 1, 5_000), &log)
                .await
                .unwrap()
        );
        assert!(
            handle_applied_config(&mut state, &fleet, reporting(1, 3, 250), &log)
                .await
                .unwrap()
        );
        drop(state);

        {
            let lines = lines.lock().unwrap();
            assert_eq!(lines.len(), 4);
            assert_eq!(
                lines[0],
                format!(
                    "Applied config node={} revision=2 interval_ms=200 outcome=new",
                    hex(1)
                )
            );
            assert_eq!(
                lines[1],
                format!(
                    "Applied config node={} revision=2 interval_ms=200 outcome=duplicate",
                    hex(1)
                )
            );
            assert_eq!(
                lines[2],
                format!(
                    "Applied config node={} revision=1 interval_ms=5000 outcome=duplicate",
                    hex(1)
                )
            );
            assert_eq!(
                lines[3],
                format!(
                    "Applied config node={} revision=3 interval_ms=250 outcome=new",
                    hex(1)
                )
            );
        }

        let (cache_control, body) =
            response_body(configs(State(Arc::clone(&config))).await.into_response()).await;
        assert_eq!(cache_control.as_deref(), Some("no-store"));
        assert_eq!(
            body,
            r#"[{"node":[1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1],"revision":3,"interval_ms":250}]"#
        );
        assert!(published.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn config_endpoints_serve_applied_and_desired_shapes_sorted_by_node() {
        use axum::response::IntoResponse;

        let (log, _lines) = recording_logger();
        let (config, _published) = memory_config_state(Arc::clone(&log));
        let fleet = FleetState::memory(false);
        {
            let mut state = config.lock().await;
            handle_applied_config(&mut state, &fleet, reporting(2, 1, 1_000), &log)
                .await
                .unwrap();
            handle_applied_config(&mut state, &fleet, reporting(1, 2, 200), &log)
                .await
                .unwrap();
        }
        for payload in [config_payload(2, 2, 500), config_payload(1, 3, 250)] {
            let axum::Json(accepted) = post_config(State(Arc::clone(&config)), Json(payload))
                .await
                .expect("both revisions are newer than the applied configs");
            assert_eq!(accepted, payload);
        }

        let (_, desired_body) = response_body(
            configs_desired(State(Arc::clone(&config)))
                .await
                .into_response(),
        )
        .await;
        assert_eq!(
            desired_body,
            concat!(
                r#"[{"node":[1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1],"revision":3,"interval_ms":250},"#,
                r#"{"node":[2,2,2,2,2,2,2,2,2,2,2,2,2,2,2,2],"revision":2,"interval_ms":500}]"#
            )
        );
        let (_, applied_body) =
            response_body(configs(State(Arc::clone(&config))).await.into_response()).await;
        assert_eq!(
            applied_body,
            concat!(
                r#"[{"node":[1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1],"revision":2,"interval_ms":200},"#,
                r#"{"node":[2,2,2,2,2,2,2,2,2,2,2,2,2,2,2,2],"revision":1,"interval_ms":1000}]"#
            )
        );
    }

    #[tokio::test]
    async fn desired_and_applied_configs_persist_across_sqlite_restart() {
        use axum::response::IntoResponse;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fleet.db");
        {
            let (log, _lines) = recording_logger();
            let (config, published) = sqlite_config_state(&path, Arc::clone(&log));
            let axum::Json(accepted) =
                post_config(State(Arc::clone(&config)), Json(config_payload(1, 2, 200)))
                    .await
                    .expect("revision 2 is accepted");
            assert_eq!(accepted, config_payload(1, 2, 200));
            let fleet = FleetState::memory(false);
            let mut state = config.lock().await;
            handle_applied_config(&mut state, &fleet, reporting(1, 2, 200), &log)
                .await
                .unwrap();
            assert_eq!(published.lock().unwrap().len(), 1);
        }

        let (log, lines) = recording_logger();
        let (config, published) = sqlite_config_state(&path, Arc::clone(&log));
        let expected =
            r#"[{"node":[1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1],"revision":2,"interval_ms":200}]"#;
        let (_, desired_body) = response_body(
            configs_desired(State(Arc::clone(&config)))
                .await
                .into_response(),
        )
        .await;
        assert_eq!(desired_body, expected);
        let (_, applied_body) =
            response_body(configs(State(Arc::clone(&config))).await.into_response()).await;
        assert_eq!(applied_body, expected);

        let axum::Json(current) = post_config(
            State(Arc::clone(&config)),
            Json(config_payload(1, 1, 5_000)),
        )
        .await
        .expect("a stale revision still returns 200");
        assert_eq!(current, config_payload(1, 2, 200));
        assert!(published.lock().unwrap().is_empty());
        assert_eq!(
            lines.lock().unwrap().last().unwrap(),
            &format!(
                "Ignored stale desired config node={} revision=1 current=2",
                hex(1)
            )
        );

        let axum::Json(returned) =
            post_config(State(Arc::clone(&config)), Json(config_payload(1, 3, 250)))
                .await
                .expect("revision 3 is newer than the stored state");
        assert_eq!(returned, config_payload(1, 3, 250));
        assert_eq!(published.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_restarted_node_gets_its_settings_again() {
        use axum::response::IntoResponse;

        async fn listed(config: &SharedConfig) -> Vec<ConfigPayload> {
            let response = configs(State(Arc::clone(config))).await.into_response();
            serde_json::from_str(&response_body(response).await.1).unwrap()
        }

        let (log, lines) = recording_logger();
        let (config, published) = memory_config_state(Arc::clone(&log));
        let mut fleet = FleetState::memory(false);
        fleet.settings = Arc::clone(&config.lock().await.settings);
        let settings = Arc::clone(&fleet.settings);
        let boot = |prefix| Reading {
            node: NodeId([1; 16]),
            record: RecordNumber {
                prefix,
                sequence: 1,
            }
            .into(),
            temperature_centi_c: 2250,
        };

        let _ = post_config(State(Arc::clone(&config)), Json(config_payload(1, 1, 200)))
            .await
            .expect("revision 1 is accepted");
        handle_telemetry_query(&fleet, &telemetry_frame(boot(1)), None, &log).await;
        handle_applied_config(
            &mut *config.lock().await,
            &fleet,
            reporting(1, 1, 200),
            &log,
        )
        .await
        .unwrap();
        assert_eq!(listed(&config).await, [config_payload(1, 1, 200)]);

        let later = now_unix_ms() + 60_000;
        settings.lock().unwrap().heard(&boot(2), later, later);
        assert!(listed(&config).await.is_empty());

        send_due_settings(&*config.lock().await, later + 1).await;
        send_due_settings(&*config.lock().await, later + 2).await;
        {
            let published = published.lock().unwrap();
            assert_eq!(published.len(), 2);
            assert_eq!(
                decode(&published[1]).unwrap(),
                Message::DesiredConfig(reporting(1, 1, 200))
            );
        }
        assert_eq!(
            lines.lock().unwrap().last().unwrap(),
            &format!(
                "Sent desired config again node={} revision=1 interval_ms=200",
                hex(1)
            )
        );

        handle_applied_config(
            &mut *config.lock().await,
            &fleet,
            reporting(1, 1, 200),
            &log,
        )
        .await
        .unwrap();
        assert_eq!(listed(&config).await, [config_payload(1, 1, 200)]);
    }

    #[tokio::test]
    async fn settings_out_of_range_change_nothing() {
        let (log, _lines) = recording_logger();
        let (config, published) = memory_config_state(log);
        for (revision, interval_ms) in [(1, 1), (1, u32::MAX), (u32::MAX, 1_000)] {
            let (status, _) = post_config(
                State(Arc::clone(&config)),
                Json(config_payload(1, revision, interval_ms)),
            )
            .await
            .expect_err("out of range");
            assert_eq!(status, StatusCode::BAD_REQUEST);

            let request = serde_json::json!({
                "schema": 1, "node": vec![1; 16], "base_revision": 0,
                "revision": revision, "interval_ms": interval_ms,
            });
            let reply =
                process_gateway_config_request(&config, request.to_string().as_bytes()).await;
            assert_eq!(reply.outcome, GatewayConfigOutcome::Invalid);
        }
        assert!(published.lock().unwrap().is_empty());
        assert!(config.lock().await.desired.is_empty());
    }

    #[tokio::test]
    async fn a_restarted_server_judges_a_node_by_its_confirmed_interval() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fleet.db");
        let mut storage = Storage::open(&path).unwrap();
        storage
            .record_applied(NodeId([2; 16]), 1, 5_000, 0)
            .unwrap();
        let (log, _lines) = recording_logger();
        let fleet = FleetState::sqlite(storage, false)
            .watch(read_watches(&[device_path()]).unwrap(), 0)
            .unwrap();
        send(&fleet, 1, 2250, &log).await;
        send(&fleet, 6, 2250, &log).await;
        assert_eq!(fault_kinds(&fleet).await, ["dropped"]);
    }

    #[tokio::test]
    async fn memory_config_state_matches_storage_request_rules() {
        let (log, _lines) = recording_logger();
        let (publisher, published) = recording_publisher();
        let mut state = ConfigState::load(publisher, None, Arc::default(), log).unwrap();
        let node = NodeId([1; 16]);

        let mismatch = state.request_desired(node, Some(1), 2, 200).await.unwrap();
        assert_eq!(
            mismatch,
            DesiredResult::Rejected {
                reason: RejectReason::BaseMismatch,
                desired: None,
                applied: None,
            }
        );
        assert!(state.desired.is_empty());

        let accepted = state.request_desired(node, Some(0), 2, 200).await.unwrap();
        let DesiredResult::Accepted { desired, applied } = accepted else {
            panic!("revision 2 from base 0 is accepted");
        };
        assert_eq!(desired.node, node);
        assert_eq!(desired.revision, 2);
        assert_eq!(desired.interval_ms, 200);
        assert!(desired.requested_at_ms > 0);
        assert_eq!(applied, None);

        let base_mismatch = state.request_desired(node, Some(1), 3, 250).await.unwrap();
        assert_eq!(
            base_mismatch,
            DesiredResult::Rejected {
                reason: RejectReason::BaseMismatch,
                desired: Some(desired.clone()),
                applied: None,
            }
        );

        let equal = state.request_desired(node, Some(2), 2, 250).await.unwrap();
        assert_eq!(
            equal,
            DesiredResult::Rejected {
                reason: RejectReason::RevisionNotNewer,
                desired: Some(desired.clone()),
                applied: None,
            }
        );

        assert!(state.record_applied(node, 5, 500).await.unwrap());
        assert!(!state.record_applied(node, 5, 100).await.unwrap());
        assert!(!state.record_applied(node, 4, 100).await.unwrap());
        assert_eq!(state.applied.get(&node.0).unwrap().revision, 5);
        assert_eq!(state.applied.get(&node.0).unwrap().interval_ms, 500);

        let behind_applied = state.request_desired(node, Some(2), 4, 250).await.unwrap();
        assert_eq!(
            behind_applied,
            DesiredResult::Rejected {
                reason: RejectReason::RevisionNotNewer,
                desired: Some(desired.clone()),
                applied: state.applied.get(&node.0).cloned(),
            }
        );

        let accepted = state.request_desired(node, Some(2), 6, 250).await.unwrap();
        assert!(matches!(accepted, DesiredResult::Accepted { .. }));
        assert_eq!(state.desired.get(&node.0).unwrap().revision, 6);
        assert!(published.lock().unwrap().is_empty());
    }

    fn gateway_config_envelope(
        schema: u32,
        node: &[u8],
        base_revision: u32,
        revision: u32,
        interval_ms: u32,
    ) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "schema": schema,
            "node": node,
            "base_revision": base_revision,
            "revision": revision,
            "interval_ms": interval_ms,
        }))
        .expect("gateway config envelope serializes")
    }

    fn gateway_config_request(
        node: &[u8],
        base_revision: u32,
        revision: u32,
        interval_ms: u32,
    ) -> Vec<u8> {
        gateway_config_envelope(1, node, base_revision, revision, interval_ms)
    }

    #[tokio::test]
    async fn gateway_config_request_accepts_after_commit_publishes_v1_and_returns_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fleet.db");
        let (log, lines) = recording_logger();
        let (config, published) = sqlite_config_state(&path, Arc::clone(&log));
        let fleet = FleetState::memory(false);
        {
            let mut state = config.lock().await;
            handle_applied_config(&mut state, &fleet, reporting(1, 1, 1_000), &log)
                .await
                .unwrap();
        }

        let reply =
            process_gateway_config_request(&config, &gateway_config_request(&[1; 16], 0, 2, 200))
                .await;
        assert_eq!(
            reply,
            GatewayConfigReply {
                schema: 1,
                outcome: GatewayConfigOutcome::Accepted,
                desired: Some(ConfigSnapshot {
                    revision: 2,
                    interval_ms: 200,
                }),
                applied: Some(ConfigSnapshot {
                    revision: 1,
                    interval_ms: 1_000,
                }),
                detail: "desired config accepted".to_string(),
            }
        );
        assert_eq!(
            serde_json::to_string(&reply).unwrap(),
            r#"{"schema":1,"outcome":"accepted","desired":{"revision":2,"interval_ms":200},"applied":{"revision":1,"interval_ms":1000},"detail":"desired config accepted"}"#
        );
        {
            let published = published.lock().unwrap();
            assert_eq!(published.len(), 1);
            assert_eq!(
                decode(&published[0]).unwrap(),
                Message::DesiredConfig(reporting(1, 2, 200))
            );
        }
        assert_eq!(
            lines.lock().unwrap().last().unwrap(),
            &format!(
                "Config request accepted node={} base=0 revision=2 interval_ms=200",
                hex(1)
            )
        );

        // The desired config is durable in storage, not only in the reply.
        drop(config);
        let (reopened, _) = sqlite_config_state(&path, log);
        let state = reopened.lock().await;
        let stored = state
            .desired
            .get(&[1; 16])
            .expect("desired config was committed");
        assert_eq!((stored.revision, stored.interval_ms), (2, 200));
    }

    #[tokio::test]
    async fn gateway_config_request_conflicts_on_base_mismatch_without_publishing() {
        let (log, lines) = recording_logger();
        let (config, published) = memory_config_state(Arc::clone(&log));

        // No desired config exists yet, so only base 0 matches.
        let empty =
            process_gateway_config_request(&config, &gateway_config_request(&[1; 16], 1, 1, 200))
                .await;
        assert_eq!(
            empty,
            GatewayConfigReply {
                schema: 1,
                outcome: GatewayConfigOutcome::Conflict,
                desired: None,
                applied: None,
                detail: "base revision 1 does not match current desired revision 0".to_string(),
            }
        );
        assert_eq!(
            serde_json::to_string(&empty).unwrap(),
            r#"{"schema":1,"outcome":"conflict","desired":null,"applied":null,"detail":"base revision 1 does not match current desired revision 0"}"#
        );
        assert_eq!(
            lines.lock().unwrap().last().unwrap(),
            &format!(
                "Config request conflict node={} base=1 revision=1 reason=base_mismatch current_desired=none current_applied=none",
                hex(1)
            )
        );
        assert!(published.lock().unwrap().is_empty());

        let accepted =
            process_gateway_config_request(&config, &gateway_config_request(&[1; 16], 0, 2, 200))
                .await;
        assert_eq!(accepted.outcome, GatewayConfigOutcome::Accepted);

        let reply =
            process_gateway_config_request(&config, &gateway_config_request(&[1; 16], 1, 3, 250))
                .await;
        assert_eq!(
            reply,
            GatewayConfigReply {
                schema: 1,
                outcome: GatewayConfigOutcome::Conflict,
                desired: Some(ConfigSnapshot {
                    revision: 2,
                    interval_ms: 200,
                }),
                applied: None,
                detail: "base revision 1 does not match current desired revision 2".to_string(),
            }
        );
        assert_eq!(
            serde_json::to_string(&reply).unwrap(),
            r#"{"schema":1,"outcome":"conflict","desired":{"revision":2,"interval_ms":200},"applied":null,"detail":"base revision 1 does not match current desired revision 2"}"#
        );
        assert_eq!(
            lines.lock().unwrap().last().unwrap(),
            &format!(
                "Config request conflict node={} base=1 revision=3 reason=base_mismatch current_desired=2 current_applied=none",
                hex(1)
            )
        );
        assert_eq!(published.lock().unwrap().len(), 1);
        let state = config.lock().await;
        let desired = state.desired.get(&[1; 16]).unwrap();
        assert_eq!((desired.revision, desired.interval_ms), (2, 200));
    }

    #[tokio::test]
    async fn gateway_config_request_conflicts_when_revision_not_newer() {
        let (log, lines) = recording_logger();
        let (config, published) = memory_config_state(Arc::clone(&log));
        let fleet = FleetState::memory(false);
        let accepted =
            process_gateway_config_request(&config, &gateway_config_request(&[1; 16], 0, 2, 200))
                .await;
        assert_eq!(accepted.outcome, GatewayConfigOutcome::Accepted);
        {
            let mut state = config.lock().await;
            handle_applied_config(&mut state, &fleet, reporting(1, 4, 400), &log)
                .await
                .unwrap();
        }

        // base matches desired 2, but revision 4 is not newer than applied 4.
        let behind_applied =
            process_gateway_config_request(&config, &gateway_config_request(&[1; 16], 2, 4, 250))
                .await;
        assert_eq!(
            behind_applied,
            GatewayConfigReply {
                schema: 1,
                outcome: GatewayConfigOutcome::Conflict,
                desired: Some(ConfigSnapshot {
                    revision: 2,
                    interval_ms: 200,
                }),
                applied: Some(ConfigSnapshot {
                    revision: 4,
                    interval_ms: 400,
                }),
                detail: "revision 4 is not newer than current revision 4".to_string(),
            }
        );
        assert_eq!(
            serde_json::to_string(&behind_applied).unwrap(),
            r#"{"schema":1,"outcome":"conflict","desired":{"revision":2,"interval_ms":200},"applied":{"revision":4,"interval_ms":400},"detail":"revision 4 is not newer than current revision 4"}"#
        );
        assert_eq!(
            lines.lock().unwrap().last().unwrap(),
            &format!(
                "Config request conflict node={} base=2 revision=4 reason=revision_not_newer current_desired=2 current_applied=4",
                hex(1)
            )
        );

        // Equal to the current desired revision is also rejected.
        let equal =
            process_gateway_config_request(&config, &gateway_config_request(&[1; 16], 2, 2, 100))
                .await;
        assert_eq!(equal.outcome, GatewayConfigOutcome::Conflict);
        assert_eq!(
            equal.detail,
            "revision 2 is not newer than current revision 4"
        );
        assert_eq!(
            lines.lock().unwrap().last().unwrap(),
            &format!(
                "Config request conflict node={} base=2 revision=2 reason=revision_not_newer current_desired=2 current_applied=4",
                hex(1)
            )
        );
        assert_eq!(published.lock().unwrap().len(), 1);
        let state = config.lock().await;
        assert_eq!(state.desired.get(&[1; 16]).unwrap().revision, 2);
        assert_eq!(state.applied.get(&[1; 16]).unwrap().revision, 4);
    }

    #[tokio::test]
    async fn gateway_config_request_rejects_invalid_envelopes_without_changes() {
        let (log, lines) = recording_logger();
        let (config, published) = memory_config_state(Arc::clone(&log));
        let node = [1u8; 16];

        let unparseable = process_gateway_config_request(&config, b"not json").await;
        assert_eq!(unparseable.schema, 1);
        assert_eq!(unparseable.outcome, GatewayConfigOutcome::Invalid);
        assert_eq!(unparseable.desired, None);
        assert_eq!(unparseable.applied, None);
        assert!(
            unparseable.detail.starts_with("invalid json: "),
            "detail was: {}",
            unparseable.detail
        );
        assert!(
            lines
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .starts_with("Config request invalid detail=invalid json: ")
        );

        let bad_schema =
            process_gateway_config_request(&config, &gateway_config_envelope(2, &node, 0, 1, 200))
                .await;
        assert_eq!(
            bad_schema,
            GatewayConfigReply {
                schema: 1,
                outcome: GatewayConfigOutcome::Invalid,
                desired: None,
                applied: None,
                detail: "unsupported schema: 2".to_string(),
            }
        );
        assert_eq!(
            serde_json::to_string(&bad_schema).unwrap(),
            r#"{"schema":1,"outcome":"invalid","desired":null,"applied":null,"detail":"unsupported schema: 2"}"#
        );
        assert_eq!(
            lines.lock().unwrap().last().unwrap(),
            &format!(
                "Config request invalid node={} base=0 revision=1 interval_ms=200 detail=unsupported schema: 2",
                hex(1)
            )
        );

        for (bad_node, len) in [([1u8; 15].to_vec(), 15), ([1u8; 17].to_vec(), 17)] {
            let reply = process_gateway_config_request(
                &config,
                &gateway_config_request(&bad_node, 0, 1, 200),
            )
            .await;
            assert_eq!(reply.outcome, GatewayConfigOutcome::Invalid);
            assert_eq!(reply.detail, format!("node must be 16 bytes, got {len}"));
            assert_eq!(reply.desired, None);
            assert_eq!(reply.applied, None);
        }
        assert_eq!(
            lines.lock().unwrap().last().unwrap(),
            &format!(
                "Config request invalid node={} base=0 revision=1 interval_ms=200 detail=node must be 16 bytes, got 17",
                "01".repeat(17)
            )
        );

        let zero_revision =
            process_gateway_config_request(&config, &gateway_config_request(&node, 0, 0, 200))
                .await;
        assert_eq!(zero_revision.detail, "revision must be greater than zero");
        let zero_interval =
            process_gateway_config_request(&config, &gateway_config_request(&node, 0, 1, 0)).await;
        assert_eq!(
            zero_interval.detail,
            "interval_ms must be greater than zero"
        );
        for reply in [&zero_revision, &zero_interval] {
            assert_eq!(reply.outcome, GatewayConfigOutcome::Invalid);
            assert_eq!(reply.desired, None);
            assert_eq!(reply.applied, None);
        }

        {
            let lines = lines.lock().unwrap();
            assert_eq!(lines.len(), 6);
            assert!(
                lines
                    .iter()
                    .all(|line| line.starts_with("Config request invalid "))
            );
        }
        assert!(published.lock().unwrap().is_empty());
        let state = config.lock().await;
        assert!(state.desired.is_empty());
        assert!(state.applied.is_empty());
    }

    #[tokio::test]
    async fn gateway_config_request_storage_error_replies_error_and_never_publishes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fleet.db");
        let (log, lines) = recording_logger();
        let (config, published) = sqlite_config_state(&path, Arc::clone(&log));
        let accepted =
            process_gateway_config_request(&config, &gateway_config_request(&[1; 16], 0, 2, 200))
                .await;
        assert_eq!(accepted.outcome, GatewayConfigOutcome::Accepted);
        {
            let state = config.lock().await;
            *state.request_fault.lock().unwrap() = Some(StorageError::MissingParent {
                path: dir.path().join("missing").join("fleet.db"),
                parent: dir.path().join("missing"),
            });
        }

        let reply =
            process_gateway_config_request(&config, &gateway_config_request(&[1; 16], 2, 3, 250))
                .await;
        assert_eq!(reply.schema, 1);
        assert_eq!(reply.outcome, GatewayConfigOutcome::Error);
        assert_eq!(
            reply.desired,
            Some(ConfigSnapshot {
                revision: 2,
                interval_ms: 200,
            })
        );
        assert_eq!(reply.applied, None);
        assert!(
            reply.detail.starts_with("storage error: "),
            "detail was: {}",
            reply.detail
        );
        assert!(
            serde_json::to_string(&reply)
                .unwrap()
                .starts_with(
                    r#"{"schema":1,"outcome":"error","desired":{"revision":2,"interval_ms":200},"applied":null,"detail":"storage error: "#
                )
        );
        assert_eq!(
            lines.lock().unwrap().last().unwrap(),
            &format!(
                "Config request error node={} base=2 revision=3 interval_ms=250 detail={}",
                hex(1),
                reply.detail
            )
        );
        assert_eq!(published.lock().unwrap().len(), 1);
        {
            let state = config.lock().await;
            assert_eq!(state.desired.get(&[1; 16]).unwrap().revision, 2);
        }

        // A retry after the storage failure clears commits and publishes.
        let retried =
            process_gateway_config_request(&config, &gateway_config_request(&[1; 16], 2, 3, 250))
                .await;
        assert_eq!(retried.outcome, GatewayConfigOutcome::Accepted);
        assert_eq!(
            retried.desired,
            Some(ConfigSnapshot {
                revision: 3,
                interval_ms: 250,
            })
        );
        {
            let published = published.lock().unwrap();
            assert_eq!(published.len(), 2);
            assert_eq!(
                decode(&published[1]).unwrap(),
                Message::DesiredConfig(reporting(1, 3, 250))
            );
        }
        drop(config);
        let (reopened, _) = sqlite_config_state(&path, log);
        let state = reopened.lock().await;
        assert_eq!(state.desired.get(&[1; 16]).unwrap().revision, 3);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_gateway_config_requests_serialize_and_keep_desired_monotonic() {
        let (log, _lines) = recording_logger();
        let (config, published) = memory_config_state(log);

        const TASKS: usize = 4;
        const ACCEPTS_PER_TASK: usize = 5;
        const MAX_ATTEMPTS: usize = 500;
        let mut handles = Vec::new();
        for _ in 0..TASKS {
            let config = Arc::clone(&config);
            handles.push(tokio::spawn(async move {
                let mut accepted = 0;
                for _ in 0..MAX_ATTEMPTS {
                    if accepted == ACCEPTS_PER_TASK {
                        break;
                    }
                    let base = {
                        let state = config.lock().await;
                        state
                            .desired
                            .get(&[1; 16])
                            .map_or(0, |config| config.revision)
                    };
                    let reply = process_gateway_config_request(
                        &config,
                        &gateway_config_request(&[1; 16], base, base + 1, 200),
                    )
                    .await;
                    match reply.outcome {
                        GatewayConfigOutcome::Accepted => accepted += 1,
                        GatewayConfigOutcome::Conflict => {}
                        other => panic!("unexpected outcome: {other:?}"),
                    }
                }
                accepted
            }));
        }
        let mut total = 0;
        for handle in handles {
            total += handle.await.unwrap();
        }
        assert_eq!(total, TASKS * ACCEPTS_PER_TASK);

        {
            let state = config.lock().await;
            let desired = state.desired.get(&[1; 16]).expect("desired exists");
            assert_eq!(desired.revision as usize, total);
        }
        let published = published.lock().unwrap();
        assert_eq!(published.len(), total);
        let revisions: Vec<u32> = published
            .iter()
            .map(|bytes| match decode(bytes).unwrap() {
                Message::DesiredConfig(config) => config.revision.get(),
                other => panic!("unexpected published message: {other:?}"),
            })
            .collect();
        assert_eq!(revisions, (1..=total as u32).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn applied_config_updates_the_fault_watch_interval() {
        let (log, _lines) = recording_logger();
        let fleet = FleetState::memory(false)
            .watch(read_watches(&[device_path()]).unwrap(), 0)
            .unwrap();
        let (config, _published) = memory_config_state(Arc::clone(&log));
        send(&fleet, 1, 2250, &log).await;

        let before = now_unix_ms();
        fleet.check_silence(before + 700, &log).await.unwrap();
        assert!(fault_kinds(&fleet).await.is_empty());

        let mut state = config.lock().await;
        handle_applied_config(&mut state, &fleet, reporting(2, 2, 200), &log)
            .await
            .unwrap();
        drop(state);

        let after = now_unix_ms();
        fleet.check_silence(after + 700, &log).await.unwrap();
        assert_eq!(fault_kinds(&fleet).await, ["silent"]);
    }

    /// Creates `<temp>/repo` with the dashboard and crate directories and
    /// returns the fake repository root.
    fn fake_repo_with_dashboard(temp: &tempfile::TempDir) -> PathBuf {
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(repo.join("apps").join("dashboard").join("dist")).unwrap();
        std::fs::create_dir_all(repo.join("apps").join("fleet-server")).unwrap();
        std::fs::write(
            repo.join("apps")
                .join("dashboard")
                .join("dist")
                .join("index.html"),
            "<title>Nixy Edge Dashboard</title>",
        )
        .unwrap();
        repo
    }

    #[test]
    fn nixy_root_env_override_wins_over_executable_and_manifest_paths() {
        let temp = tempfile::tempdir().unwrap();
        let env_repo = fake_repo_with_dashboard(&temp);
        let exe = temp.path().join("other/target/debug/fleet-server");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        let manifest_dir = temp.path().join("third/apps/fleet-server");
        std::fs::create_dir_all(&manifest_dir).unwrap();

        let resolved =
            resolve_repo_root_with(Some(env_repo.to_str().unwrap()), Some(&exe), &manifest_dir)
                .unwrap();
        assert_eq!(resolved, env_repo);
        assert_eq!(
            resolve_dashboard_dir_with(&resolved).unwrap(),
            env_repo.join("apps").join("dashboard").join("dist")
        );
    }

    #[test]
    fn nixy_root_rejects_relative_paths_and_ignores_empty_values() {
        let temp = tempfile::tempdir().unwrap();
        let repo = fake_repo_with_dashboard(&temp);
        let manifest_dir = repo.join("apps").join("fleet-server");

        let err = resolve_repo_root_with(Some("relative/path"), None, &manifest_dir).unwrap_err();
        assert!(err.contains(NIXY_ROOT_ENV), "error was: {err}");
        assert!(err.contains("must be an absolute path"), "error was: {err}");

        let resolved = resolve_repo_root_with(Some(""), None, &manifest_dir).unwrap();
        assert_eq!(resolved, repo);
    }

    #[test]
    fn executable_layout_resolves_repo_root_when_manifest_is_unrelated() {
        let temp = tempfile::tempdir().unwrap();
        let repo = fake_repo_with_dashboard(&temp);
        let exe = repo.join("target").join("debug").join("fleet-server");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        let unrelated_manifest = temp.path().join("elsewhere/apps/fleet-server");

        let resolved = resolve_repo_root_with(None, Some(&exe), &unrelated_manifest).unwrap();
        assert_eq!(resolved, repo);
    }

    #[test]
    fn manifest_dir_falls_back_to_repo_root_two_levels_up() {
        let temp = tempfile::tempdir().unwrap();
        let repo = fake_repo_with_dashboard(&temp);
        let manifest_dir = repo.join("apps").join("fleet-server");
        // A test binary under target/debug/deps does not imply a repo root.
        let exe = temp
            .path()
            .join("unrelated/target/debug/deps/fleet_server-test");

        let resolved = resolve_repo_root_with(None, Some(&exe), &manifest_dir).unwrap();
        assert_eq!(resolved, repo);
        assert!(resolve_dashboard_dir_with(&resolved).is_ok());
    }

    #[test]
    fn missing_dashboard_dir_error_names_the_resolved_path() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("empty-repo");
        std::fs::create_dir_all(&repo).unwrap();
        let expected = repo.join("apps").join("dashboard").join("dist");

        let err = resolve_dashboard_dir_with(&repo).unwrap_err();
        assert!(err.contains(expected.to_str().unwrap()), "error was: {err}");
        assert!(err.contains(repo.to_str().unwrap()), "error was: {err}");
    }

    #[test]
    fn resolve_repo_root_locates_the_workspace_root() {
        // Must not depend on built dashboard assets: CI runs `cargo test`
        // before `trunk build`, so `apps/dashboard/dist` may not exist yet.
        let root = resolve_repo_root().unwrap();
        assert!(
            root.join("Cargo.toml").is_file(),
            "resolved root was: {}",
            root.display()
        );
        assert!(
            root.join("apps")
                .join("fleet-server")
                .join("Cargo.toml")
                .is_file(),
            "resolved root was: {}",
            root.display()
        );
    }

    const OTA_FIXTURES: &str = "../../bench/fixtures/ota";

    fn ota_fixture_path(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(OTA_FIXTURES)
            .join(name)
    }

    fn ota_fixture(name: &str) -> Vec<u8> {
        std::fs::read(ota_fixture_path(name)).expect("OTA fixture is readable")
    }

    fn ota_fixture_sha(name: &str) -> String {
        sha256_hex(&ota_fixture(name))
    }

    fn ota_trust_store() -> TrustStore {
        read_trust_store(&ota_fixture_path("test-trusted-keys.json")).expect("test keys load")
    }

    fn ota_state_with(
        dir: &tempfile::TempDir,
        trust_store: Option<TrustStore>,
        max_package_bytes: usize,
        chunk_size: usize,
        heartbeat_timeout_ms: i64,
    ) -> (SharedOta, Arc<StdMutex<Vec<String>>>) {
        let (log, lines) = recording_logger();
        let storage = Arc::new(StdMutex::new(
            Storage::open(dir.path().join("fleet.db")).expect("storage opens"),
        ));
        let ota = Arc::new(OtaState {
            trust_store,
            storage: Some(storage),
            sending: StdMutex::new(None),
            max_package_bytes,
            chunk_size,
            heartbeat_timeout_ms,
            heartbeat_sweep_ms: 1_000,
            log,
            storage_fault: StdMutex::new(None),
        });
        (ota, lines)
    }

    fn enabled_ota_state(dir: &tempfile::TempDir) -> (SharedOta, Arc<StdMutex<Vec<String>>>) {
        ota_state_with(
            dir,
            Some(ota_trust_store()),
            DEFAULT_OTA_MAX_PACKAGE_BYTES,
            DEFAULT_CHUNK_SIZE,
            15_000,
        )
    }

    fn ota_state_without_storage(
        trust_store: Option<TrustStore>,
    ) -> (SharedOta, Arc<StdMutex<Vec<String>>>) {
        let (log, lines) = recording_logger();
        let ota = Arc::new(OtaState {
            trust_store,
            storage: None,
            sending: StdMutex::new(None),
            max_package_bytes: DEFAULT_OTA_MAX_PACKAGE_BYTES,
            chunk_size: DEFAULT_CHUNK_SIZE,
            heartbeat_timeout_ms: 15_000,
            heartbeat_sweep_ms: 1_000,
            log,
            storage_fault: StdMutex::new(None),
        });
        (ota, lines)
    }

    async fn ota_response_json(
        response: Response,
    ) -> (StatusCode, Option<String>, serde_json::Value) {
        let status = response.status();
        let cache_control = response
            .headers()
            .get(CACHE_CONTROL)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("response body is readable");
        let value = serde_json::from_slice(&body).expect("response body is json");
        (status, cache_control, value)
    }

    async fn upload_fixture(ota: &SharedOta, name: &str) -> Response {
        post_ota_package(State(Arc::clone(ota)), Ok(Bytes::from(ota_fixture(name)))).await
    }

    fn rollout_request(
        kind: &str,
        target: &str,
        version: u32,
        sha256: &str,
        devices: &[&str],
    ) -> OtaRolloutRequest {
        OtaRolloutRequest {
            schema: OTA_SCHEMA,
            kind: kind.to_string(),
            target: target.to_string(),
            version,
            sha256: sha256.to_string(),
            devices: devices.iter().map(|device| (*device).to_string()).collect(),
        }
    }

    async fn create_rollout(ota: &SharedOta, request: OtaRolloutRequest) -> Response {
        post_ota_rollout(State(Arc::clone(ota)), Ok(Json(request))).await
    }

    async fn ota_query(ota: &SharedOta, payload: serde_json::Value) -> serde_json::Value {
        let bytes = process_ota_query(
            ota,
            &serde_json::to_vec(&payload).expect("query serializes"),
        )
        .await;
        serde_json::from_slice(&bytes).expect("query reply is json")
    }

    async fn heartbeat_query(
        ota: &SharedOta,
        device_id: &str,
        version: u32,
        sha256: Option<&str>,
        state: &str,
        detail: &str,
    ) -> serde_json::Value {
        ota_query(
            ota,
            serde_json::json!({
                "schema": 1,
                "op": "heartbeat",
                "device_id": device_id,
                "kind": "pi-os",
                "target": "pi-gateway",
                "installed_version": version,
                "installed_sha256": sha256,
                "state": state,
                "detail": detail,
            }),
        )
        .await
    }

    fn ota_log_lines(lines: &Arc<StdMutex<Vec<String>>>) -> Vec<String> {
        lines.lock().unwrap().clone()
    }

    #[test]
    fn ota_config_defaults_and_flags_parse() {
        let default = parse_config(Vec::new(), None).unwrap();
        assert_eq!(default.ota_trusted_keys, None);
        assert_eq!(default.ota_max_package_bytes, 67_108_864);
        assert_eq!(default.chunk_size, 16_384);
        assert_eq!(default.heartbeat_timeout_ms, 15_000);
        assert_eq!(default.heartbeat_sweep_ms, 1_000);
        assert!(!default.ota_enabled());

        let flags = [
            "--ota-trusted-keys",
            "keys.json",
            "--ota-max-package-bytes",
            "1024",
            "--chunk-size",
            "65536",
            "--heartbeat-timeout-ms",
            "2000",
            "--heartbeat-sweep-ms",
            "200",
        ]
        .map(str::to_string);
        let parsed = parse_config(flags, None).unwrap();
        assert_eq!(parsed.ota_trusted_keys, Some(PathBuf::from("keys.json")));
        assert_eq!(parsed.ota_max_package_bytes, 1024);
        assert_eq!(parsed.chunk_size, 65_536);
        assert_eq!(parsed.heartbeat_timeout_ms, 2_000);
        assert_eq!(parsed.heartbeat_sweep_ms, 200);

        let inline = [
            "--db=/tmp/fleet.db",
            "--ota-trusted-keys=/tmp/keys.json",
            "--ota-max-package-bytes=4096",
            "--chunk-size=1",
            "--heartbeat-timeout-ms=100",
            "--heartbeat-sweep-ms=10",
        ]
        .map(str::to_string);
        let parsed = parse_config(inline, None).unwrap();
        assert_eq!(parsed.db_path, Some(PathBuf::from("/tmp/fleet.db")));
        assert_eq!(
            parsed.ota_trusted_keys,
            Some(PathBuf::from("/tmp/keys.json"))
        );
        assert_eq!(parsed.ota_max_package_bytes, 4096);
        assert_eq!(parsed.chunk_size, 1);
        assert_eq!(parsed.heartbeat_timeout_ms, 100);
        assert_eq!(parsed.heartbeat_sweep_ms, 10);
        assert!(parsed.ota_enabled());

        let with_db =
            parse_config(["--db".to_string(), "/tmp/fleet.db".to_string()], None).unwrap();
        assert!(!with_db.ota_enabled());
        let with_keys = parse_config(
            [
                "--ota-trusted-keys".to_string(),
                "/tmp/keys.json".to_string(),
            ],
            None,
        )
        .unwrap();
        assert!(!with_keys.ota_enabled());
    }

    #[test]
    fn ota_config_rejects_invalid_flag_values() {
        let bad = [
            vec!["--chunk-size".to_string(), "0".to_string()],
            vec!["--chunk-size".to_string(), "65537".to_string()],
            vec!["--chunk-size".to_string(), "abc".to_string()],
            vec!["--ota-max-package-bytes".to_string(), "0".to_string()],
            vec!["--ota-max-package-bytes".to_string(), "abc".to_string()],
            vec!["--heartbeat-timeout-ms".to_string(), "0".to_string()],
            vec!["--heartbeat-sweep-ms".to_string(), "0".to_string()],
            vec!["--ota-trusted-keys".to_string()],
            vec!["--ota-trusted-keys".to_string(), String::new()],
            vec!["--ota-trusted-keys=".to_string()],
            vec!["--chunk-size".to_string()],
        ];
        for args in bad {
            assert!(
                parse_config(args.clone(), None).is_err(),
                "args should fail: {args:?}"
            );
        }
        assert!(parse_config(["--chunk-size".to_string(), "65536".to_string()], None).is_ok());
    }

    #[test]
    fn read_trust_store_loads_keys_and_rejects_invalid_files() {
        let store = read_trust_store(&ota_fixture_path("test-trusted-keys.json")).unwrap();
        assert_eq!(store.len(), 3);
        assert!(store.contains(1));
        assert!(store.contains(2));
        assert!(store.contains(3));

        let dir = tempfile::tempdir().unwrap();
        let bad = [
            ("empty.json", "[]"),
            ("bad.json", "not json"),
            (
                "five.json",
                concat!(
                    r#"[{"key_id":1,"public_key":""#,
                    "0000000000000000000000000000000000000000000000000000000000000000",
                    r#""},{"key_id":2,"public_key":""#,
                    "0000000000000000000000000000000000000000000000000000000000000000",
                    r#""},{"key_id":3,"public_key":""#,
                    "0000000000000000000000000000000000000000000000000000000000000000",
                    r#""},{"key_id":4,"public_key":""#,
                    "0000000000000000000000000000000000000000000000000000000000000000",
                    r#""},{"key_id":1,"public_key":""#,
                    "0000000000000000000000000000000000000000000000000000000000000000",
                    r#""}]"#,
                ),
            ),
        ];
        for (name, content) in bad {
            let path = dir.path().join(name);
            std::fs::write(&path, content).unwrap();
            assert!(
                read_trust_store(&path).is_err(),
                "{name} should be rejected"
            );
        }
        assert!(read_trust_store(&dir.path().join("missing.json")).is_err());
    }

    #[tokio::test]
    async fn ota_package_upload_accepts_valid_and_duplicate() {
        let dir = tempfile::tempdir().unwrap();
        let (ota, lines) = enabled_ota_state(&dir);
        let bytes = ota_fixture("pi-os-v1.nixyota");
        let sha = sha256_hex(&bytes);

        let (status, cache, body) =
            ota_response_json(upload_fixture(&ota, "pi-os-v1.nixyota").await).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(cache.as_deref(), Some("no-store"));
        assert_eq!(
            body,
            serde_json::json!({
                "schema": 1,
                "sha256": sha,
                "kind": "pi-os",
                "target": "pi-gateway",
                "version": 1,
                "label": "0.1.0",
                "size": bytes.len(),
            })
        );
        assert_eq!(
            ota_log_lines(&lines).last().unwrap(),
            &format!(
                "OTA package stored sha256={sha} kind=pi-os target=pi-gateway version=1 label=0.1.0 size={}",
                bytes.len()
            )
        );

        let (status, cache, body) =
            ota_response_json(upload_fixture(&ota, "pi-os-v1.nixyota").await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(cache.as_deref(), Some("no-store"));
        assert_eq!(body["sha256"], sha);
        assert_eq!(
            ota_log_lines(&lines).last().unwrap(),
            &format!("OTA package duplicate sha256={sha}")
        );

        let stored = ota
            .storage
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .ota_package(&sha)
            .unwrap()
            .unwrap();
        assert_eq!(stored.bytes, bytes);
        assert_eq!(stored.meta.version, 1);
        assert_eq!(stored.meta.size, bytes.len() as u64);
        assert_eq!(
            stored.meta.manifest_json,
            String::from_utf8(Package::parse(&bytes).unwrap().manifest_bytes().to_vec()).unwrap()
        );
    }

    #[tokio::test]
    async fn ota_package_upload_accepts_stm32_node_fixture() {
        let dir = tempfile::tempdir().unwrap();
        let (ota, lines) = enabled_ota_state(&dir);
        let bytes = ota_fixture("mcu-v1.nixyota");
        let sha = sha256_hex(&bytes);
        let (status, _, body) =
            ota_response_json(upload_fixture(&ota, "mcu-v1.nixyota").await).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(body["sha256"], sha);
        assert_eq!(body["kind"], "stm32-node");
        assert_eq!(body["target"], "stm32f103rb");
        assert_eq!(body["version"], 1);
        assert_eq!(body["label"], "0.3.0");
        assert_eq!(
            ota_log_lines(&lines).last().unwrap(),
            &format!(
                "OTA package stored sha256={sha} kind=stm32-node target=stm32f103rb version=1 label=0.3.0 size={}",
                bytes.len()
            )
        );
    }

    #[tokio::test]
    async fn ota_package_upload_rejects_invalid_and_too_large() {
        let dir = tempfile::tempdir().unwrap();
        let (ota, lines) = enabled_ota_state(&dir);

        let (status, cache, body) =
            ota_response_json(upload_fixture(&ota, "pi-os-v2-tampered.nixyota").await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(cache.as_deref(), Some("no-store"));
        assert_eq!(body["schema"], 1);
        assert_eq!(body["error"], "invalid");
        assert!(
            body["detail"]
                .as_str()
                .is_some_and(|detail| !detail.is_empty())
        );

        let garbage = post_ota_package(
            State(Arc::clone(&ota)),
            Ok(Bytes::from_static(b"not a package")),
        )
        .await;
        let (status, _, body) = ota_response_json(garbage).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "invalid");

        let small_dir = tempfile::tempdir().unwrap();
        let (small_ota, _) = ota_state_with(
            &small_dir,
            Some(ota_trust_store()),
            8,
            DEFAULT_CHUNK_SIZE,
            15_000,
        );
        let bytes = ota_fixture("pi-os-v1.nixyota");
        assert!(bytes.len() > 8);
        let (status, _, body) =
            ota_response_json(post_ota_package(State(small_ota), Ok(Bytes::from(bytes))).await)
                .await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(body["schema"], 1);
        assert_eq!(body["error"], "too_large");

        let status = ota
            .storage
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .ota_status(0, 1_000)
            .unwrap();
        assert!(status.packages.is_empty());
        assert!(
            ota_log_lines(&lines)
                .iter()
                .all(|line| !line.starts_with("OTA package stored"))
        );
    }

    #[tokio::test]
    async fn ota_package_router_enforces_default_body_limit_with_json_413() {
        use tower::ServiceExt as _;

        let dir = tempfile::tempdir().unwrap();
        let (ota, _lines) = ota_state_with(
            &dir,
            Some(ota_trust_store()),
            32,
            DEFAULT_CHUNK_SIZE,
            15_000,
        );
        let app = ota_router(ota);
        let request = axum::http::Request::builder()
            .method("POST")
            .uri("/ota/packages")
            .header("content-type", "application/octet-stream")
            .body(axum::body::Body::from(vec![0u8; 64]))
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        let (status, cache, body) = ota_response_json(response).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(cache.as_deref(), Some("no-store"));
        assert_eq!(body["schema"], 1);
        assert_eq!(body["error"], "too_large");
    }

    #[tokio::test]
    async fn ota_disabled_returns_503_and_empty_status_without_keys_or_db() {
        let dir = tempfile::tempdir().unwrap();
        let (no_keys, _) = ota_state_with(
            &dir,
            None,
            DEFAULT_OTA_MAX_PACKAGE_BYTES,
            DEFAULT_CHUNK_SIZE,
            15_000,
        );
        let (no_db, _) = ota_state_without_storage(Some(ota_trust_store()));
        for ota in [no_keys, no_db] {
            assert!(!ota.enabled());
            let bytes = ota_fixture("pi-os-v1.nixyota");
            let (status, cache, body) = ota_response_json(
                post_ota_package(State(Arc::clone(&ota)), Ok(Bytes::from(bytes))).await,
            )
            .await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(cache.as_deref(), Some("no-store"));
            assert_eq!(body["schema"], 1);
            assert_eq!(body["error"], "ota_disabled");

            let request = rollout_request(
                "pi-os",
                "pi-gateway",
                1,
                &ota_fixture_sha("pi-os-v1.nixyota"),
                &["pi-gateway-01"],
            );
            let (status, _, body) = ota_response_json(
                post_ota_rollout(State(Arc::clone(&ota)), Ok(Json(request))).await,
            )
            .await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(body["error"], "ota_disabled");

            let (status, cache, body) =
                ota_response_json(get_ota_status(State(Arc::clone(&ota))).await).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(cache.as_deref(), Some("no-store"));
            assert_eq!(
                body,
                serde_json::json!({
                    "schema": 1,
                    "enabled": false,
                    "packages": [],
                    "devices": [],
                    "rollouts": [],
                })
            );

            let reply = ota_query(
                &ota,
                serde_json::json!({
                    "schema": 1,
                    "op": "chunk",
                    "sha256": ota_fixture_sha("pi-os-v1.nixyota"),
                    "offset": 0,
                }),
            )
            .await;
            assert_eq!(reply["outcome"], "error");
        }
    }

    #[tokio::test]
    async fn ota_rollout_create_existing_busy_unknown_and_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let (ota, lines) = enabled_ota_state(&dir);
        let _ = ota_response_json(upload_fixture(&ota, "pi-os-v1.nixyota").await).await;
        let sha1 = ota_fixture_sha("pi-os-v1.nixyota");

        let request = rollout_request(
            "pi-os",
            "pi-gateway",
            1,
            &sha1,
            &["pi-gateway-01", "pi-gateway-02"],
        );
        let (status, cache, created) =
            ota_response_json(create_rollout(&ota, request.clone()).await).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(cache.as_deref(), Some("no-store"));
        assert_eq!(created["id"], 1);
        assert_eq!(created["kind"], "pi-os");
        assert_eq!(created["target"], "pi-gateway");
        assert_eq!(created["version"], 1);
        assert_eq!(created["sha256"], sha1);
        assert_eq!(created["state"], "in_progress");
        assert_eq!(created["canary"], "pi-gateway-01");
        assert_eq!(created["devices"][0]["device_id"], "pi-gateway-01");
        assert_eq!(created["devices"][0]["position"], 0);
        assert_eq!(created["devices"][0]["state"], "pending");
        assert_eq!(created["devices"][0]["detail"], "");
        assert_eq!(created["devices"][1]["device_id"], "pi-gateway-02");
        assert_eq!(created["devices"][1]["position"], 1);
        assert!(created["created_at_ms"].as_i64().unwrap() > 0);
        assert_eq!(created["updated_at_ms"], created["created_at_ms"]);
        assert_eq!(
            ota_log_lines(&lines).last().unwrap(),
            &format!(
                "OTA rollout created id=1 version=1 sha256={sha1} devices=2 canary=pi-gateway-01"
            )
        );

        let (status, _, existing) = ota_response_json(create_rollout(&ota, request).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(existing, created);
        assert_eq!(
            ota_log_lines(&lines)
                .iter()
                .filter(|line| line.starts_with("OTA rollout created"))
                .count(),
            1
        );

        let _ = ota_response_json(upload_fixture(&ota, "pi-os-v2.nixyota").await).await;
        let sha2 = ota_fixture_sha("pi-os-v2.nixyota");
        let busy = rollout_request("pi-os", "pi-gateway", 2, &sha2, &["pi-gateway-01"]);
        let (status, _, body) = ota_response_json(create_rollout(&ota, busy).await).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"], "device_busy");

        let unknown = rollout_request(
            "pi-os",
            "pi-gateway",
            1,
            &"0".repeat(64),
            &["pi-gateway-03"],
        );
        let (status, _, body) = ota_response_json(create_rollout(&ota, unknown).await).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "unknown_package");

        let mismatch = rollout_request("pi-os", "pi-gateway", 2, &sha1, &["pi-gateway-03"]);
        let (status, _, body) = ota_response_json(create_rollout(&ota, mismatch).await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "invalid");

        let mut bad_schema = rollout_request("pi-os", "pi-gateway", 1, &sha1, &["pi-gateway-03"]);
        bad_schema.schema = 2;
        let (status, _, body) = ota_response_json(create_rollout(&ota, bad_schema).await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "invalid");

        for devices in [vec![], vec![""], vec!["a", "a"], vec!["x"; 33]] {
            let request = OtaRolloutRequest {
                schema: 1,
                kind: "pi-os".into(),
                target: "pi-gateway".into(),
                version: 1,
                sha256: sha1.clone(),
                devices: devices.iter().map(|device| device.to_string()).collect(),
            };
            let (status, _, body) = ota_response_json(create_rollout(&ota, request).await).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "devices {devices:?}");
            assert_eq!(body["error"], "invalid");
        }
        for (kind, target, version, sha256) in [
            ("bogus", "pi-gateway", 1, sha1.clone()),
            ("pi-os", "", 1, sha1.clone()),
            ("pi-os", "pi-gateway", 0, sha1.clone()),
            ("pi-os", "pi-gateway", 1, "abc".to_string()),
        ] {
            let request = rollout_request(kind, target, version, &sha256, &["pi-gateway-03"]);
            let (status, _, body) = ota_response_json(create_rollout(&ota, request).await).await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "request {kind}/{target}/{version}"
            );
            assert_eq!(body["error"], "invalid");
        }

        let status = ota
            .storage
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .ota_status(now_unix_ms(), 15_000)
            .unwrap();
        assert_eq!(status.rollouts.len(), 1);
    }

    #[tokio::test]
    async fn ota_rollout_http_route_rejects_malformed_json_with_400_shape() {
        use tower::ServiceExt as _;

        let dir = tempfile::tempdir().unwrap();
        let (ota, _lines) = enabled_ota_state(&dir);
        let app = ota_router(ota);
        let request = axum::http::Request::builder()
            .method("POST")
            .uri("/ota/rollouts")
            .header("content-type", "application/json")
            .body(axum::body::Body::from("{not json"))
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        let (status, cache, body) = ota_response_json(response).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(cache.as_deref(), Some("no-store"));
        assert_eq!(body["schema"], 1);
        assert_eq!(body["error"], "invalid");
    }

    #[tokio::test]
    async fn ota_status_shape_and_heartbeat_online_stale() {
        let dir = tempfile::tempdir().unwrap();
        let (ota, _lines) = enabled_ota_state(&dir);
        let _ = ota_response_json(upload_fixture(&ota, "pi-os-v1.nixyota").await).await;
        let sha1 = ota_fixture_sha("pi-os-v1.nixyota");
        let request = rollout_request("pi-os", "pi-gateway", 1, &sha1, &["pi-gateway-01"]);
        let (_, _, rollout) = ota_response_json(create_rollout(&ota, request).await).await;
        let rollout_id = rollout["id"].as_i64().unwrap();

        let reply = heartbeat_query(&ota, "pi-gateway-01", 0, None, "idle", "").await;
        assert_eq!(reply["outcome"], "accepted");
        assert!(reply["update"].is_object());

        let state = ota
            .storage
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .ota_status(now_unix_ms(), 15_000)
            .unwrap();
        let last = state.devices[0].last_heartbeat_at_ms;

        let (status, cache, body) =
            ota_response_json(get_ota_status(State(Arc::clone(&ota))).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(cache.as_deref(), Some("no-store"));
        assert_eq!(body["schema"], 1);
        assert_eq!(body["enabled"], true);
        assert_eq!(
            body["packages"],
            serde_json::json!([{
                "sha256": sha1,
                "kind": "pi-os",
                "target": "pi-gateway",
                "version": 1,
                "label": "0.1.0",
                "size": ota_fixture("pi-os-v1.nixyota").len(),
            }])
        );
        assert_eq!(body["devices"][0]["device_id"], "pi-gateway-01");
        assert_eq!(body["devices"][0]["kind"], "pi-os");
        assert_eq!(body["devices"][0]["target"], "pi-gateway");
        assert_eq!(body["devices"][0]["installed_version"], 0);
        assert!(body["devices"][0]["installed_sha256"].is_null());
        assert_eq!(body["devices"][0]["state"], "idle");
        assert_eq!(body["devices"][0]["detail"], "");
        assert_eq!(body["devices"][0]["last_heartbeat_at_ms"], last);
        assert_eq!(body["devices"][0]["heartbeat"], "online");
        assert_eq!(body["rollouts"][0]["id"], rollout_id);
        assert_eq!(body["rollouts"][0]["state"], "in_progress");
        assert_eq!(body["rollouts"][0]["canary"], "pi-gateway-01");
        assert_eq!(body["rollouts"][0]["devices"][0]["state"], "in_progress");
        assert_eq!(body["rollouts"][0]["devices"][0]["detail"], "");

        let online = build_ota_status(&ota, last + 15_000).await.unwrap();
        assert_eq!(online.devices[0].heartbeat, "online");
        let stale = build_ota_status(&ota, last + 15_001).await.unwrap();
        assert_eq!(stale.devices[0].heartbeat, "stale");
    }

    #[tokio::test]
    async fn ota_query_heartbeat_commits_before_reply_and_logs() {
        let dir = tempfile::tempdir().unwrap();
        let (ota, lines) = enabled_ota_state(&dir);
        let sha1 = ota_fixture_sha("pi-os-v1.nixyota");
        let reply =
            heartbeat_query(&ota, "pi-gateway-01", 1, Some(&sha1), "active", "healthy").await;
        assert_eq!(
            reply,
            serde_json::json!({
                "schema": 1,
                "outcome": "accepted",
                "heartbeat": "online",
                "update": null,
            })
        );
        // The heartbeat is already committed when the reply bytes exist.
        let status = ota
            .storage
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .ota_status(now_unix_ms(), 15_000)
            .unwrap();
        assert_eq!(status.devices.len(), 1);
        assert_eq!(status.devices[0].device_id, "pi-gateway-01");
        assert_eq!(status.devices[0].installed_version, 1);
        assert_eq!(
            status.devices[0].installed_sha256.as_deref(),
            Some(sha1.as_str())
        );
        assert_eq!(status.devices[0].state, DeviceState::Active);
        assert_eq!(status.devices[0].detail, "healthy");
        assert_eq!(
            ota_log_lines(&lines).last().unwrap(),
            "OTA heartbeat device=pi-gateway-01 version=1 state=active"
        );
    }

    #[tokio::test]
    async fn ota_query_heartbeat_invalid_and_error() {
        let dir = tempfile::tempdir().unwrap();
        let (ota, _lines) = enabled_ota_state(&dir);

        for payload in [
            serde_json::json!({"schema": 2, "op": "heartbeat"}),
            serde_json::json!({"schema": 1, "op": "heartbeat"}),
            serde_json::json!({"schema": 1, "op": "heartbeat", "device_id": "", "kind": "pi-os", "target": "pi-gateway", "installed_version": 0, "installed_sha256": null, "state": "idle", "detail": ""}),
            serde_json::json!({"schema": 1, "op": "heartbeat", "device_id": "d", "kind": "bogus", "target": "pi-gateway", "installed_version": 0, "installed_sha256": null, "state": "idle", "detail": ""}),
            serde_json::json!({"schema": 1, "op": "heartbeat", "device_id": "d", "kind": "pi-os", "target": "", "installed_version": 0, "installed_sha256": null, "state": "idle", "detail": ""}),
            serde_json::json!({"schema": 1, "op": "heartbeat", "device_id": "d", "kind": "pi-os", "target": "pi-gateway", "installed_version": 0, "installed_sha256": "abc", "state": "idle", "detail": ""}),
            serde_json::json!({"schema": 1, "op": "heartbeat", "device_id": "d", "kind": "pi-os", "target": "pi-gateway", "installed_version": 0, "installed_sha256": null, "state": "bogus", "detail": ""}),
        ] {
            let reply = ota_query(&ota, payload.clone()).await;
            assert_eq!(reply["schema"], 1);
            assert_eq!(reply["outcome"], "invalid", "payload {payload}");
            assert!(
                reply["detail"]
                    .as_str()
                    .is_some_and(|detail| !detail.is_empty())
            );
        }
        let raw = process_ota_query(&ota, b"not json").await;
        let reply: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(reply["outcome"], "invalid");
        let reply = ota_query(&ota, serde_json::json!({"schema": 1, "op": "bogus"})).await;
        assert_eq!(reply["outcome"], "invalid");
        let reply = ota_query(&ota, serde_json::json!({"op": "heartbeat"})).await;
        assert_eq!(reply["outcome"], "invalid");

        let status = ota
            .storage
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .ota_status(now_unix_ms(), 15_000)
            .unwrap();
        assert!(status.devices.is_empty());

        *ota.storage_fault.lock().unwrap() = Some("injected failure".to_string());
        let reply = heartbeat_query(&ota, "pi-gateway-01", 0, None, "idle", "").await;
        assert_eq!(reply["schema"], 1);
        assert_eq!(reply["outcome"], "error");
        assert_eq!(reply["detail"], "injected failure");
    }

    #[tokio::test]
    async fn ota_rollout_can_be_resumed_and_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        let (ota, lines) = enabled_ota_state(&dir);
        let _ = ota_response_json(upload_fixture(&ota, "pi-os-v1.nixyota").await).await;
        let sha = ota_fixture_sha("pi-os-v1.nixyota");
        let request = rollout_request("pi-os", "pi-gateway", 1, &sha, &["pi-gateway-01"]);
        let (status, _, _) = ota_response_json(create_rollout(&ota, request).await).await;
        assert_eq!(status, StatusCode::CREATED);

        let resume = || resume_ota_rollout(State(Arc::clone(&ota)), UrlPath(1));
        let (status, _, body) = ota_response_json(resume().await).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"], "wrong_state");

        let failed = serde_json::json!({
            "schema": 1, "op": "heartbeat", "device_id": "pi-gateway-01",
            "kind": "pi-os", "target": "pi-gateway", "installed_version": 0,
            "installed_sha256": null, "state": "failed",
            "detail": "rejected:download_failed", "attempt_sha256": sha,
        });
        ota_query(&ota, failed.clone()).await;
        let (status, _, body) = ota_response_json(resume().await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["state"], "in_progress");
        assert_eq!(ota_query(&ota, failed).await["update"]["version"], 1);

        let cancel = |id| cancel_ota_rollout(State(Arc::clone(&ota)), UrlPath(id));
        let (status, _, body) = ota_response_json(cancel(1).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["state"], "cancelled");
        let (status, _, body) = ota_response_json(cancel(2).await).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "unknown_rollout");

        let lines = lines.lock().unwrap();
        for line in ["OTA rollout resumed id=1", "OTA rollout cancelled id=1"] {
            assert!(lines.iter().any(|logged| logged == line), "{line}");
        }
    }

    #[tokio::test]
    async fn chunks_read_the_package_once_and_free_it_when_idle() {
        let dir = tempfile::tempdir().unwrap();
        let (ota, _lines) = enabled_ota_state(&dir);
        let _ = ota_response_json(upload_fixture(&ota, "pi-os-v1.nixyota").await).await;
        let chunk = serde_json::json!({
            "schema": 1, "op": "chunk", "offset": 0,
            "sha256": ota_fixture_sha("pi-os-v1.nixyota"),
        });
        let first = ota_query(&ota, chunk.clone()).await;
        assert_eq!(first["outcome"], "chunk");

        // The second chunk does not touch the database.
        *ota.storage_fault.lock().unwrap() = Some("database read".to_string());
        assert_eq!(ota_query(&ota, chunk.clone()).await, first);

        ota.drop_idle_package(Instant::now());
        assert!(ota.sending.lock().unwrap().is_some());
        ota.drop_idle_package(Instant::now() + SENDING_IDLE);
        assert_eq!(ota_query(&ota, chunk).await["outcome"], "error");
    }

    #[tokio::test]
    async fn ota_query_chunk_serves_base64_slices_and_errors() {
        let dir = tempfile::tempdir().unwrap();
        let (ota, _lines) = ota_state_with(
            &dir,
            Some(ota_trust_store()),
            DEFAULT_OTA_MAX_PACKAGE_BYTES,
            16,
            15_000,
        );
        let bytes = ota_fixture("pi-os-v1.nixyota");
        let sha = sha256_hex(&bytes);
        let _ = ota_response_json(upload_fixture(&ota, "pi-os-v1.nixyota").await).await;

        let reply = ota_query(
            &ota,
            serde_json::json!({"schema": 1, "op": "chunk", "sha256": sha.clone(), "offset": 0}),
        )
        .await;
        assert_eq!(reply["schema"], 1);
        assert_eq!(reply["outcome"], "chunk");
        assert_eq!(reply["sha256"], sha);
        assert_eq!(reply["offset"], 0);
        assert_eq!(reply["total_size"].as_u64(), Some(bytes.len() as u64));
        let data = BASE64_STANDARD
            .decode(reply["data"].as_str().unwrap())
            .unwrap();
        assert_eq!(data, bytes[..16]);

        let last_offset = (bytes.len() - 1) / 16 * 16;
        let reply = ota_query(
            &ota,
            serde_json::json!({"schema": 1, "op": "chunk", "sha256": sha.clone(), "offset": last_offset}),
        )
        .await;
        assert_eq!(reply["outcome"], "chunk");
        let data = BASE64_STANDARD
            .decode(reply["data"].as_str().unwrap())
            .unwrap();
        assert_eq!(data, bytes[last_offset..]);
        assert!(data.len() <= 16);

        let past_end = bytes.len();
        for payload in [
            serde_json::json!({"schema": 1, "op": "chunk", "sha256": sha.clone(), "offset": past_end}),
            serde_json::json!({"schema": 1, "op": "chunk", "sha256": "abc", "offset": 0}),
            serde_json::json!({"schema": 2, "op": "chunk", "sha256": sha.clone(), "offset": 0}),
            serde_json::json!({"schema": 1, "op": "chunk", "sha256": sha.clone()}),
        ] {
            let reply = ota_query(&ota, payload.clone()).await;
            assert_eq!(reply["outcome"], "invalid", "payload {payload}");
        }
        let missing = ota_query(
            &ota,
            serde_json::json!({"schema": 1, "op": "chunk", "sha256": "0".repeat(64), "offset": 0}),
        )
        .await;
        assert_eq!(missing["outcome"], "not_found");

        // The package is read from the database again once it left memory.
        ota.drop_idle_package(Instant::now() + SENDING_IDLE);
        *ota.storage_fault.lock().unwrap() = Some("injected failure".to_string());
        let reply = ota_query(
            &ota,
            serde_json::json!({"schema": 1, "op": "chunk", "sha256": sha, "offset": 0}),
        )
        .await;
        assert_eq!(reply["outcome"], "error");
    }

    #[tokio::test]
    async fn ota_query_delivery_ack_commits_and_applies_rollout_rules() {
        let dir = tempfile::tempdir().unwrap();
        let (ota, lines) = enabled_ota_state(&dir);
        let _ = ota_response_json(upload_fixture(&ota, "pi-os-v1.nixyota").await).await;
        let sha1 = ota_fixture_sha("pi-os-v1.nixyota");
        let request = rollout_request(
            "pi-os",
            "pi-gateway",
            1,
            &sha1,
            &["pi-gateway-01", "pi-gateway-02"],
        );
        let (_, _, rollout) = ota_response_json(create_rollout(&ota, request).await).await;
        let rollout_id = rollout["id"].as_i64().unwrap();

        let ack = serde_json::json!({
            "schema": 1,
            "op": "delivery_ack",
            "device_id": "pi-gateway-01",
            "kind": "pi-os",
            "target": "pi-gateway",
            "version": 1,
            "sha256": sha1.clone(),
            "outcome": "installed",
            "active_version": 1,
            "active_sha256": sha1.clone(),
            "detail": "health check passed",
        });
        let reply = ota_query(&ota, ack).await;
        assert_eq!(
            reply,
            serde_json::json!({"schema": 1, "outcome": "accepted"})
        );
        // The device and rollout state are committed before the reply exists.
        let status = ota
            .storage
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .ota_status(now_unix_ms(), 15_000)
            .unwrap();
        assert_eq!(status.devices[0].installed_version, 1);
        assert_eq!(
            status.devices[0].installed_sha256.as_deref(),
            Some(sha1.as_str())
        );
        assert_eq!(status.devices[0].state, DeviceState::Active);
        assert_eq!(
            status.rollouts[0].devices[0].state,
            storage::RolloutDeviceState::Active
        );
        assert_eq!(status.rollouts[0].state, RolloutState::InProgress);
        assert_eq!(
            ota_log_lines(&lines).last().unwrap(),
            "OTA delivery ack device=pi-gateway-01 version=1 outcome=installed"
        );

        let ack2 = serde_json::json!({
            "schema": 1,
            "op": "delivery_ack",
            "device_id": "pi-gateway-02",
            "kind": "pi-os",
            "target": "pi-gateway",
            "version": 1,
            "sha256": sha1.clone(),
            "outcome": "installed",
            "active_version": 1,
            "active_sha256": sha1.clone(),
            "detail": "health check passed",
        });
        let reply = ota_query(&ota, ack2).await;
        assert_eq!(reply["outcome"], "accepted");
        let status = ota
            .storage
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .ota_status(now_unix_ms(), 15_000)
            .unwrap();
        assert_eq!(status.rollouts[0].state, RolloutState::Completed);
        assert!(
            ota_log_lines(&lines)
                .iter()
                .any(|line| line == &format!("OTA rollout completed id={rollout_id} version=1"))
        );

        let _ = ota_response_json(upload_fixture(&ota, "pi-os-v2.nixyota").await).await;
        let sha2 = ota_fixture_sha("pi-os-v2.nixyota");
        let request2 = rollout_request("pi-os", "pi-gateway", 2, &sha2, &["pi-gateway-01"]);
        let (_, _, rollout2) = ota_response_json(create_rollout(&ota, request2).await).await;
        let rollout2_id = rollout2["id"].as_i64().unwrap();
        let ack3 = serde_json::json!({
            "schema": 1,
            "op": "delivery_ack",
            "device_id": "pi-gateway-01",
            "kind": "pi-os",
            "target": "pi-gateway",
            "version": 2,
            "sha256": sha2.clone(),
            "outcome": "rolled_back",
            "active_version": 1,
            "active_sha256": sha1.clone(),
            "detail": "health check failed",
        });
        let reply = ota_query(&ota, ack3).await;
        assert_eq!(reply["outcome"], "accepted");
        let status = ota
            .storage
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .ota_status(now_unix_ms(), 15_000)
            .unwrap();
        assert_eq!(status.rollouts[1].state, RolloutState::Paused);
        assert_eq!(status.devices[0].installed_version, 1);
        assert_eq!(status.devices[0].state, DeviceState::RolledBack);
        assert!(ota_log_lines(&lines).iter().any(|line| line
            == &format!(
                "OTA rollout paused id={rollout2_id} device=pi-gateway-01 reason=rolled_back"
            )));

        let bad = ota_query(
            &ota,
            serde_json::json!({
                "schema": 1, "op": "delivery_ack", "device_id": "pi-gateway-01",
                "kind": "pi-os", "target": "pi-gateway", "version": 1, "sha256": sha1.clone(),
                "outcome": "bogus", "active_version": 1, "active_sha256": sha1.clone(), "detail": "",
            }),
        )
        .await;
        assert_eq!(bad["outcome"], "invalid");
        for payload in [
            serde_json::json!({"schema": 1, "op": "delivery_ack", "device_id": "", "kind": "pi-os", "target": "pi-gateway", "version": 1, "sha256": sha1.clone(), "outcome": "installed", "active_version": 1, "active_sha256": sha1.clone(), "detail": ""}),
            serde_json::json!({"schema": 1, "op": "delivery_ack", "device_id": "d", "kind": "pi-os", "target": "pi-gateway", "version": 0, "sha256": sha1.clone(), "outcome": "installed", "active_version": 1, "active_sha256": sha1.clone(), "detail": ""}),
            serde_json::json!({"schema": 1, "op": "delivery_ack", "device_id": "d", "kind": "pi-os", "target": "pi-gateway", "version": 1, "sha256": "abc", "outcome": "installed", "active_version": 1, "active_sha256": sha1.clone(), "detail": ""}),
            serde_json::json!({"schema": 1, "op": "delivery_ack", "device_id": "d", "kind": "pi-os", "target": "pi-gateway", "version": 1, "sha256": sha1.clone(), "outcome": "installed", "active_version": 1, "active_sha256": "abc", "detail": ""}),
        ] {
            let reply = ota_query(&ota, payload.clone()).await;
            assert_eq!(reply["outcome"], "invalid", "payload {payload}");
        }
        *ota.storage_fault.lock().unwrap() = Some("injected failure".to_string());
        let reply = ota_query(
            &ota,
            serde_json::json!({
                "schema": 1, "op": "delivery_ack", "device_id": "pi-gateway-01",
                "kind": "pi-os", "target": "pi-gateway", "version": 2, "sha256": sha2,
                "outcome": "failed", "active_version": 1, "active_sha256": sha1,
                "detail": "failed",
            }),
        )
        .await;
        assert_eq!(reply["outcome"], "error");
    }

    #[tokio::test]
    async fn ota_canary_gating_pause_and_completion_through_server() {
        let dir = tempfile::tempdir().unwrap();
        let (ota, lines) = enabled_ota_state(&dir);
        let v1_bytes = ota_fixture("pi-os-v1.nixyota");
        let sha1 = sha256_hex(&v1_bytes);
        let _ = ota_response_json(upload_fixture(&ota, "pi-os-v1.nixyota").await).await;
        let request = rollout_request(
            "pi-os",
            "pi-gateway",
            1,
            &sha1,
            &["pi-gateway-01", "pi-gateway-02"],
        );
        let (_, _, rollout) = ota_response_json(create_rollout(&ota, request).await).await;
        let rollout_id = rollout["id"].as_i64().unwrap();

        // A non-canary device is not offered the package before the canary is active.
        let reply = heartbeat_query(&ota, "pi-gateway-02", 0, None, "idle", "").await;
        assert!(reply["update"].is_null());

        let reply = heartbeat_query(&ota, "pi-gateway-01", 0, None, "idle", "").await;
        assert_eq!(reply["outcome"], "accepted");
        assert_eq!(
            reply["update"],
            serde_json::json!({
                "sha256": sha1,
                "kind": "pi-os",
                "target": "pi-gateway",
                "version": 1,
                "label": "0.1.0",
                "size": v1_bytes.len(),
                "chunk_size": DEFAULT_CHUNK_SIZE,
            })
        );
        assert!(ota_log_lines(&lines).iter().any(|line| line
            == &format!("OTA update offered device=pi-gateway-01 version=1 sha256={sha1}")));

        // The canary is in progress, not yet active: still no offer for the peer.
        let reply = heartbeat_query(&ota, "pi-gateway-02", 0, None, "idle", "").await;
        assert!(reply["update"].is_null());

        let reply =
            heartbeat_query(&ota, "pi-gateway-01", 1, Some(&sha1), "active", "healthy").await;
        assert_eq!(reply["outcome"], "accepted");
        assert!(reply["update"].is_null());

        let reply = heartbeat_query(&ota, "pi-gateway-02", 0, None, "idle", "").await;
        assert_eq!(
            reply["update"]["sha256"], sha1,
            "the peer is offered once the canary is active"
        );
        assert!(ota_log_lines(&lines).iter().any(|line| line
            == &format!("OTA update offered device=pi-gateway-02 version=1 sha256={sha1}")));

        let reply =
            heartbeat_query(&ota, "pi-gateway-02", 1, Some(&sha1), "active", "healthy").await;
        assert_eq!(reply["outcome"], "accepted");
        assert!(reply["update"].is_null());
        assert!(
            ota_log_lines(&lines)
                .iter()
                .any(|line| line == &format!("OTA rollout completed id={rollout_id} version=1"))
        );
        let status = ota
            .storage
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .ota_status(now_unix_ms(), 15_000)
            .unwrap();
        assert_eq!(status.rollouts[0].state, RolloutState::Completed);
        assert!(
            status.rollouts[0]
                .devices
                .iter()
                .all(|device| device.state == storage::RolloutDeviceState::Active)
        );

        // A rolled_back report pauses the rollout and stops further offers.
        let _ = ota_response_json(upload_fixture(&ota, "pi-os-v2.nixyota").await).await;
        let sha2 = ota_fixture_sha("pi-os-v2.nixyota");
        let request2 = rollout_request(
            "pi-os",
            "pi-gateway",
            2,
            &sha2,
            &["pi-gateway-01", "pi-gateway-02"],
        );
        let (_, _, rollout2) = ota_response_json(create_rollout(&ota, request2).await).await;
        let rollout2_id = rollout2["id"].as_i64().unwrap();
        let reply = heartbeat_query(&ota, "pi-gateway-01", 1, Some(&sha1), "idle", "").await;
        assert_eq!(reply["update"]["sha256"], sha2);
        let reply = heartbeat_query(
            &ota,
            "pi-gateway-01",
            1,
            Some(&sha1),
            "rolled_back",
            "health_check_failed",
        )
        .await;
        assert_eq!(reply["outcome"], "accepted");
        assert!(reply["update"].is_null());
        assert!(ota_log_lines(&lines).iter().any(|line| line
            == &format!(
                "OTA rollout paused id={rollout2_id} device=pi-gateway-01 reason=rolled_back"
            )));
        let reply = heartbeat_query(&ota, "pi-gateway-02", 1, Some(&sha1), "idle", "").await;
        assert!(reply["update"].is_null());
        let status = ota
            .storage
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .ota_status(now_unix_ms(), 15_000)
            .unwrap();
        assert_eq!(status.rollouts[1].state, RolloutState::Paused);

        // A failed report pauses another rollout with reason=failed.
        let request3 = rollout_request("pi-os", "pi-gateway", 2, &sha2, &["pi-gateway-02"]);
        let (_, _, rollout3) = ota_response_json(create_rollout(&ota, request3).await).await;
        let rollout3_id = rollout3["id"].as_i64().unwrap();
        let reply = heartbeat_query(&ota, "pi-gateway-02", 1, Some(&sha1), "idle", "").await;
        assert_eq!(reply["update"]["sha256"], sha2);
        let reply =
            heartbeat_query(&ota, "pi-gateway-02", 1, Some(&sha1), "failed", "rejected").await;
        assert_eq!(reply["outcome"], "accepted");
        assert!(ota_log_lines(&lines).iter().any(|line| line
            == &format!("OTA rollout paused id={rollout3_id} device=pi-gateway-02 reason=failed")));
        let status = ota
            .storage
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .ota_status(now_unix_ms(), 15_000)
            .unwrap();
        assert_eq!(status.rollouts[2].state, RolloutState::Paused);
    }

    #[tokio::test]
    async fn ota_sweep_logs_stale_paused_and_recovered_transitions() {
        let dir = tempfile::tempdir().unwrap();
        let (ota, lines) = ota_state_with(
            &dir,
            Some(ota_trust_store()),
            DEFAULT_OTA_MAX_PACKAGE_BYTES,
            16,
            1_000,
        );
        let sha1 = ota_fixture_sha("pi-os-v1.nixyota");
        let _ = ota_response_json(upload_fixture(&ota, "pi-os-v1.nixyota").await).await;
        let request = rollout_request(
            "pi-os",
            "pi-gateway",
            1,
            &sha1,
            &["pi-gateway-01", "pi-gateway-02"],
        );
        let (_, _, rollout) = ota_response_json(create_rollout(&ota, request).await).await;
        let rollout_id = rollout["id"].as_i64().unwrap();
        let _ = heartbeat_query(&ota, "pi-gateway-01", 0, None, "idle", "").await;
        let _ = heartbeat_query(&ota, "pi-gateway-02", 0, None, "idle", "").await;

        let now = now_unix_ms() + 5_000;
        sweep_once(&ota, now).await;
        let logged = ota_log_lines(&lines);
        assert!(
            logged
                .iter()
                .any(|line| line.starts_with("OTA heartbeat stale device=pi-gateway-01 age_ms=")),
            "logged: {logged:?}"
        );
        assert!(
            logged
                .iter()
                .any(|line| line.starts_with("OTA heartbeat stale device=pi-gateway-02 age_ms=")),
            "logged: {logged:?}"
        );
        assert!(logged.iter().any(|line| line
            == &format!(
                "OTA rollout paused id={rollout_id} device=pi-gateway-01 reason=heartbeat_stale"
            )));
        let stale_status = build_ota_status(&ota, now).await.unwrap();
        assert_eq!(stale_status.rollouts[0].state, "paused");
        assert!(
            stale_status
                .devices
                .iter()
                .all(|device| device.heartbeat == "stale")
        );

        // A second sweep does not repeat transitions.
        let count = logged.len();
        sweep_once(&ota, now + 1_000).await;
        assert_eq!(ota_log_lines(&lines).len(), count);

        // A fresh heartbeat clears the stale flag and logs recovery.
        let reply =
            heartbeat_query(&ota, "pi-gateway-01", 1, Some(&sha1), "active", "healthy").await;
        assert_eq!(reply["outcome"], "accepted");
        assert_eq!(
            ota_log_lines(&lines).last().unwrap(),
            "OTA heartbeat recovered device=pi-gateway-01"
        );
        let status = ota
            .storage
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .ota_status(now_unix_ms(), 1_000)
            .unwrap();
        assert_eq!(
            status.devices[0].heartbeat,
            storage::HeartbeatHealth::Online
        );

        // A rollout created for an already-stale device is paused on the next sweep.
        let _ = heartbeat_query(&ota, "pi-gateway-03", 0, None, "idle", "").await;
        let stale_at = now_unix_ms() + 5_000;
        sweep_once(&ota, stale_at).await;
        assert!(
            ota_log_lines(&lines)
                .iter()
                .any(|line| line.starts_with("OTA heartbeat stale device=pi-gateway-03 age_ms="))
        );
        let request3 = rollout_request("pi-os", "pi-gateway", 1, &sha1, &["pi-gateway-03"]);
        let (_, _, rollout3) = ota_response_json(create_rollout(&ota, request3).await).await;
        let rollout3_id = rollout3["id"].as_i64().unwrap();
        sweep_once(&ota, stale_at + 1_000).await;
        assert!(ota_log_lines(&lines).iter().any(|line| line
            == &format!(
                "OTA rollout paused id={rollout3_id} device=pi-gateway-03 reason=heartbeat_stale"
            )));
        let status = ota
            .storage
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .ota_status(stale_at + 1_000, 1_000)
            .unwrap();
        let paused = status
            .rollouts
            .iter()
            .find(|rollout| rollout.id == rollout3_id)
            .expect("rollout 3 exists");
        assert_eq!(paused.state, RolloutState::Paused);
    }

    #[tokio::test]
    async fn ota_state_persists_packages_rollouts_and_devices_across_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fleet.db");
        let sha1 = ota_fixture_sha("pi-os-v1.nixyota");
        let bytes = ota_fixture("pi-os-v1.nixyota");
        let rollout_id;
        {
            let (log, _lines) = recording_logger();
            let storage = Arc::new(StdMutex::new(Storage::open(&path).unwrap()));
            let ota = Arc::new(OtaState {
                trust_store: Some(ota_trust_store()),
                storage: Some(storage),
                sending: StdMutex::new(None),
                max_package_bytes: DEFAULT_OTA_MAX_PACKAGE_BYTES,
                chunk_size: DEFAULT_CHUNK_SIZE,
                heartbeat_timeout_ms: 15_000,
                heartbeat_sweep_ms: 1_000,
                log,
                storage_fault: StdMutex::new(None),
            });
            let _ = ota_response_json(upload_fixture(&ota, "pi-os-v1.nixyota").await).await;
            let request = rollout_request("pi-os", "pi-gateway", 1, &sha1, &["pi-gateway-01"]);
            let (_, _, rollout) = ota_response_json(create_rollout(&ota, request).await).await;
            rollout_id = rollout["id"].as_i64().unwrap();
            let _ = heartbeat_query(&ota, "pi-gateway-01", 0, None, "idle", "").await;
        }

        let (log, _lines) = recording_logger();
        let storage = Arc::new(StdMutex::new(Storage::open(&path).unwrap()));
        let ota = Arc::new(OtaState {
            trust_store: Some(ota_trust_store()),
            storage: Some(storage),
            sending: StdMutex::new(None),
            max_package_bytes: DEFAULT_OTA_MAX_PACKAGE_BYTES,
            chunk_size: DEFAULT_CHUNK_SIZE,
            heartbeat_timeout_ms: 15_000,
            heartbeat_sweep_ms: 1_000,
            log,
            storage_fault: StdMutex::new(None),
        });
        let (status, _, body) =
            ota_response_json(get_ota_status(State(Arc::clone(&ota))).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["enabled"], true);
        assert_eq!(body["packages"][0]["sha256"], sha1);
        assert_eq!(body["rollouts"][0]["id"], rollout_id);
        assert_eq!(body["rollouts"][0]["devices"][0]["state"], "in_progress");
        assert_eq!(body["devices"][0]["device_id"], "pi-gateway-01");

        let reply = ota_query(
            &ota,
            serde_json::json!({"schema": 1, "op": "chunk", "sha256": sha1, "offset": 0}),
        )
        .await;
        assert_eq!(reply["outcome"], "chunk");
        let data = BASE64_STANDARD
            .decode(reply["data"].as_str().unwrap())
            .unwrap();
        assert_eq!(data, bytes);
    }

    const ANALYTICS_FIXTURES: &str = "../../bench/fixtures/analytics";
    const MODEL_SHA256: &str = "c7cd5eba4ece52547dc8172419ff56a72dc6a207641476498af168a121f0317d";

    fn analytics_fixture_path(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(ANALYTICS_FIXTURES)
            .join(name)
    }

    fn analytics_fixture(name: &str) -> Vec<u8> {
        std::fs::read(analytics_fixture_path(name)).expect("analytics fixture is readable")
    }

    fn decode_hex_16(value: &str) -> [u8; 16] {
        let mut bytes = [0u8; 16];
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte =
                u8::from_str_radix(&value[index * 2..index * 2 + 2], 16).expect("fixture hex pair");
        }
        bytes
    }

    /// Parses the replay dataset rows the server consumes.
    fn replay_readings() -> Vec<Reading> {
        let text = String::from_utf8(analytics_fixture("advisory-replay-v1.jsonl"))
            .expect("replay fixture is UTF-8");
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                let row: serde_json::Value =
                    serde_json::from_str(line).expect("replay row is JSON");
                Reading {
                    node: NodeId(decode_hex_16(row["node"].as_str().expect("node hex"))),
                    record: RecordId(decode_hex_16(row["record"].as_str().expect("record hex"))),
                    temperature_centi_c: i16::try_from(
                        row["temperature_centi_c"].as_i64().expect("temperature"),
                    )
                    .expect("temperature fits i16"),
                }
            })
            .collect()
    }

    fn loaded_advisory(log: &Logger, canary_node: Option<[u8; 16]>) -> AdvisoryState {
        let trust_store = ota_trust_store();
        load_advisory_model(
            &analytics_fixture_path("model-v1.nixyota"),
            Some(&trust_store),
            canary_node,
            log,
        )
        .expect("model-v1 fixture verifies")
    }

    fn advisory_sqlite(
        dir: &tempfile::TempDir,
        log: &Logger,
        canary_node: Option<[u8; 16]>,
        readings_max_rows: u64,
        advisories_max_rows: u64,
    ) -> Arc<FleetState> {
        Arc::new(
            FleetState::sqlite(
                Storage::open(dir.path().join("fleet.db")).expect("storage opens"),
                false,
            )
            .with_caps(readings_max_rows, advisories_max_rows)
            .with_advisory(Some(loaded_advisory(log, canary_node))),
        )
    }

    fn log_has(lines: &Arc<StdMutex<Vec<String>>>, needle: &str) -> bool {
        lines
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.contains(needle))
    }

    fn log_count(lines: &Arc<StdMutex<Vec<String>>>, needle: &str) -> usize {
        lines
            .lock()
            .unwrap()
            .iter()
            .filter(|line| line.contains(needle))
            .count()
    }

    fn advisory_lines(lines: &Arc<StdMutex<Vec<String>>>) -> Vec<String> {
        lines
            .lock()
            .unwrap()
            .iter()
            .filter(|line| line.starts_with("Advisory alert "))
            .cloned()
            .collect()
    }

    async fn send_reading(state: &FleetState, reading: Reading, log: &Logger) -> QueryReply {
        handle_telemetry_query(state, &telemetry_frame(reading), None, log).await
    }

    async fn advisories_response(
        state: &Arc<FleetState>,
    ) -> (StatusCode, Option<String>, String, serde_json::Value) {
        let response = advisories(State(Arc::clone(state)))
            .await
            .expect("advisories handler succeeds")
            .into_response();
        let status = response.status();
        let cache_control = response
            .headers()
            .get(CACHE_CONTROL)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("response body is readable");
        let text = String::from_utf8(body.to_vec()).expect("response body is UTF-8");
        let value = serde_json::from_str(&text).expect("response body is JSON");
        (status, cache_control, text, value)
    }

    fn node_two_readings() -> Vec<Reading> {
        replay_readings()
            .into_iter()
            .filter(|reading| reading.node.0 == [2; 16])
            .collect()
    }

    #[test]
    fn advisory_config_defaults_and_flags_parse() {
        let default = parse_config(Vec::new(), None).unwrap();
        assert_eq!(default.advisory_model_package, None);
        assert_eq!(default.advisory_canary_node, None);
        assert_eq!(default.readings_max_rows, 10_000_000);
        assert_eq!(default.advisories_max_rows, 100_000);

        let canary = "02020202020202020202020202020202";
        let flags = [
            "--advisory-model-package",
            "/tmp/model.nixyota",
            "--ota-trusted-keys",
            "/tmp/keys.json",
            "--advisory-canary-node",
            canary,
            "--readings-max-rows",
            "500",
            "--advisories-max-rows",
            "50",
        ]
        .map(str::to_string);
        let parsed = parse_config(flags, None).unwrap();
        assert_eq!(
            parsed.advisory_model_package,
            Some(PathBuf::from("/tmp/model.nixyota"))
        );
        assert_eq!(parsed.advisory_canary_node, Some([2; 16]));
        assert_eq!(parsed.readings_max_rows, 500);
        assert_eq!(parsed.advisories_max_rows, 50);

        let inline = [
            "--advisory-model-package=/tmp/inline.nixyota".to_string(),
            format!("--advisory-canary-node={canary}"),
            "--readings-max-rows=7".to_string(),
            "--advisories-max-rows=9".to_string(),
        ];
        let parsed = parse_config(inline, None).unwrap();
        assert_eq!(
            parsed.advisory_model_package,
            Some(PathBuf::from("/tmp/inline.nixyota"))
        );
        assert_eq!(parsed.advisory_canary_node, Some([2; 16]));
        assert_eq!(parsed.readings_max_rows, 7);
        assert_eq!(parsed.advisories_max_rows, 9);
    }

    #[test]
    fn advisory_caps_come_from_environment_with_flag_precedence() {
        let env = ConfigEnv {
            readings_max_rows: Some("42".to_string()),
            advisories_max_rows: Some("43".to_string()),
            ..ConfigEnv::default()
        };
        let parsed = parse_config_with_env(Vec::new(), &env).unwrap();
        assert_eq!(parsed.readings_max_rows, 42);
        assert_eq!(parsed.advisories_max_rows, 43);

        let flags = [
            "--readings-max-rows".to_string(),
            "5".to_string(),
            "--advisories-max-rows".to_string(),
            "6".to_string(),
        ];
        let parsed = parse_config_with_env(flags, &env).unwrap();
        assert_eq!(parsed.readings_max_rows, 5);
        assert_eq!(parsed.advisories_max_rows, 6);

        let empty = ConfigEnv {
            readings_max_rows: Some(String::new()),
            advisories_max_rows: Some(String::new()),
            ..ConfigEnv::default()
        };
        let parsed = parse_config_with_env(Vec::new(), &empty).unwrap();
        assert_eq!(parsed.readings_max_rows, DEFAULT_READINGS_MAX_ROWS);
        assert_eq!(parsed.advisories_max_rows, DEFAULT_ADVISORIES_MAX_ROWS);

        let bad = [
            ConfigEnv {
                readings_max_rows: Some("0".into()),
                ..ConfigEnv::default()
            },
            ConfigEnv {
                readings_max_rows: Some("abc".into()),
                ..ConfigEnv::default()
            },
            ConfigEnv {
                advisories_max_rows: Some("0".into()),
                ..ConfigEnv::default()
            },
            ConfigEnv {
                advisories_max_rows: Some("abc".into()),
                ..ConfigEnv::default()
            },
        ];
        for env in bad {
            assert!(parse_config_with_env(Vec::new(), &env).is_err());
        }
    }

    #[test]
    fn advisory_config_rejects_invalid_flag_values() {
        let canary = "02020202020202020202020202020202";
        let bad = [
            vec!["--advisory-canary-node".to_string(), canary.to_string()],
            vec![
                "--advisory-model-package".to_string(),
                "/tmp/m.nixyota".to_string(),
                "--advisory-canary-node".to_string(),
                "0202".to_string(),
            ],
            vec![
                "--advisory-model-package".to_string(),
                "/tmp/m.nixyota".to_string(),
                "--advisory-canary-node".to_string(),
                "0202020202020202020202020202020z".to_string(),
            ],
            vec![
                "--advisory-model-package".to_string(),
                "/tmp/m.nixyota".to_string(),
                "--advisory-canary-node".to_string(),
                "0202020202020202020202020202020A".to_string(),
            ],
            vec!["--advisory-model-package".to_string()],
            vec!["--advisory-model-package".to_string(), String::new()],
            vec!["--advisory-model-package=".to_string()],
            vec!["--advisory-canary-node".to_string()],
            vec!["--readings-max-rows".to_string(), "0".to_string()],
            vec!["--readings-max-rows".to_string(), "abc".to_string()],
            vec!["--readings-max-rows".to_string()],
            vec!["--advisories-max-rows".to_string(), "0".to_string()],
            vec!["--advisories-max-rows".to_string(), "abc".to_string()],
            vec!["--advisories-max-rows".to_string()],
            vec!["--readings-max-rows=0".to_string()],
            vec!["--advisories-max-rows=0".to_string()],
        ];
        for args in bad {
            assert!(
                parse_config(args.clone(), None).is_err(),
                "args should fail: {args:?}"
            );
        }
        assert!(
            parse_config(
                [
                    "--advisory-model-package".to_string(),
                    "/tmp/m.nixyota".to_string(),
                    "--advisory-canary-node".to_string(),
                    canary.to_string(),
                ],
                None
            )
            .is_ok()
        );
    }

    #[test]
    fn load_advisory_model_accepts_fixture_and_logs_metadata() {
        let (log, lines) = recording_logger();
        let store = ota_trust_store();
        let state = load_advisory_model(
            &analytics_fixture_path("model-v1.nixyota"),
            Some(&store),
            Some([2; 16]),
            &log,
        )
        .unwrap();
        assert_eq!(state.model_id, "temp-ewma-baseline");
        assert_eq!(state.model_version, 1);
        assert_eq!(state.model_sha256, MODEL_SHA256);
        assert_eq!(state.algorithm, "ewma_control");
        assert_eq!(state.canary_node, Some([2; 16]));
        assert_eq!(state.engine.lock().unwrap().tracked_nodes(), 0);
        {
            let lines = lines.lock().unwrap();
            assert_eq!(
                lines[0],
                format!(
                    "Advisory model loaded id=temp-ewma-baseline version=1 sha256={MODEL_SHA256} algorithm=ewma_control target=fleet-server"
                )
            );
            assert_eq!(
                lines[1],
                "Advisory canary scope node=02020202020202020202020202020202"
            );
        }

        let (log, lines) = recording_logger();
        let state = load_advisory_model(
            &analytics_fixture_path("model-v1.nixyota"),
            Some(&store),
            None,
            &log,
        )
        .unwrap();
        assert_eq!(state.canary_node, None);
        let lines = lines.lock().unwrap();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with("Advisory model loaded "));
    }

    #[test]
    fn load_advisory_model_rejects_tampered_bad_eval_wrong_target_and_missing_keys() {
        let store = ota_trust_store();
        let cases: [(&str, Option<&TrustStore>, &[&str]); 4] = [
            (
                "model-v1-tampered.nixyota",
                Some(&store),
                &["verify:", "payload SHA-256 mismatch"],
            ),
            (
                "model-v1-bad-eval.nixyota",
                Some(&store),
                &["invalid model payload", "did not pass"],
            ),
            (
                "model-v1-wrong-target.nixyota",
                Some(&store),
                &["wrong target", "pi-gateway"],
            ),
            ("model-v1.nixyota", None, &["missing_trusted_keys"]),
        ];
        for (name, trust, needles) in cases {
            let (log, lines) = recording_logger();
            let error = load_advisory_model(&analytics_fixture_path(name), trust, None, &log)
                .err()
                .expect("model package is rejected");
            for needle in needles {
                assert!(
                    error.contains(needle),
                    "{name}: detail {error:?} should contain {needle:?}"
                );
            }
            assert!(
                !log_has(&lines, "Advisory model loaded"),
                "{name}: rejection must not log a loaded model"
            );
        }

        // A trust store that only knows key 2 rejects key_id 1.
        let entries: Vec<ota::TrustedKey> =
            serde_json::from_slice(&ota_fixture("test-trusted-keys.json")).unwrap();
        let only_key2: Vec<ota::TrustedKey> =
            entries.into_iter().filter(|key| key.key_id == 2).collect();
        let store_without_key1 = TrustStore::from_entries(&only_key2).unwrap();
        let (log, _lines) = recording_logger();
        let error = load_advisory_model(
            &analytics_fixture_path("model-v1.nixyota"),
            Some(&store_without_key1),
            None,
            &log,
        )
        .err()
        .expect("unknown key id is rejected");
        assert!(error.contains("unknown trusted key_id 1"), "{error}");

        let (log, _lines) = recording_logger();
        let missing = load_advisory_model(
            &analytics_fixture_path("missing-model.nixyota"),
            Some(&store),
            None,
            &log,
        )
        .err()
        .expect("missing package is rejected");
        assert!(
            missing.contains("failed to read model package"),
            "{missing}"
        );

        let dir = tempfile::tempdir().unwrap();
        let garbage = dir.path().join("garbage.nixyota");
        std::fs::write(&garbage, b"not a package").unwrap();
        let (log, _lines) = recording_logger();
        let error = load_advisory_model(&garbage, Some(&store), None, &log)
            .err()
            .expect("garbage package is rejected");
        assert!(error.contains("parse:"), "{error}");
    }

    #[tokio::test]
    async fn advisories_endpoint_is_disabled_without_model_package() {
        let state = Arc::new(FleetState::memory(false));
        let (status, cache, body, value) = advisories_response(&state).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(cache.as_deref(), Some("no-store"));
        assert_eq!(
            body,
            r#"{"schema":1,"enabled":false,"model":null,"scope":null,"advisories":[]}"#
        );
        assert_eq!(value["enabled"], false);
        assert!(value["model"].is_null());
        assert!(value["scope"].is_null());
        assert_eq!(value["advisories"].as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn advisories_endpoint_reports_enabled_model_and_scope() {
        let dir = tempfile::tempdir().unwrap();
        let (log, _lines) = recording_logger();
        let state = advisory_sqlite(
            &dir,
            &log,
            None,
            DEFAULT_READINGS_MAX_ROWS,
            DEFAULT_ADVISORIES_MAX_ROWS,
        );
        let (status, cache, body, _value) = advisories_response(&state).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(cache.as_deref(), Some("no-store"));
        assert_eq!(
            body,
            format!(
                r#"{{"schema":1,"enabled":true,"model":{{"model_id":"temp-ewma-baseline","model_version":1,"model_sha256":"{MODEL_SHA256}","algorithm":"ewma_control"}},"scope":{{"kind":"all","node":null}},"advisories":[]}}"#
            )
        );

        let canary_dir = tempfile::tempdir().unwrap();
        let state = advisory_sqlite(
            &canary_dir,
            &log,
            Some([2; 16]),
            DEFAULT_READINGS_MAX_ROWS,
            DEFAULT_ADVISORIES_MAX_ROWS,
        );
        let (_, _, _, value) = advisories_response(&state).await;
        assert_eq!(value["scope"]["kind"], "canary");
        assert_eq!(
            value["scope"]["node"],
            serde_json::to_value([2u8; 16]).unwrap()
        );
    }

    #[tokio::test]
    async fn advisories_route_serves_get_with_no_store() {
        use tower::ServiceExt as _;
        let state = Arc::new(FleetState::memory(false));
        let app = Router::new()
            .route("/advisories", get(advisories))
            .with_state(state);
        let request = axum::http::Request::builder()
            .uri("/advisories")
            .body(axum::body::Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[CACHE_CONTROL].to_str().unwrap(),
            "no-store"
        );
    }

    #[tokio::test]
    async fn advisory_scoring_runs_only_for_inserted_readings() {
        let dir = tempfile::tempdir().unwrap();
        let (log, lines) = recording_logger();
        let state = advisory_sqlite(
            &dir,
            &log,
            None,
            DEFAULT_READINGS_MAX_ROWS,
            DEFAULT_ADVISORIES_MAX_ROWS,
        );
        let readings = node_two_readings();
        assert_eq!(readings.len(), 24);

        // The normal prefix produces no advisory.
        for reading in &readings[..8] {
            assert!(matches!(
                send_reading(&state, *reading, &log).await,
                QueryReply::Ack(_)
            ));
        }
        assert_eq!(advisory_lines(&lines).len(), 0);
        assert_eq!(state.recent_advisories().await.unwrap().len(), 0);

        // The anomaly suffix produces medium, high, and low advisories.
        for reading in &readings[8..] {
            assert!(matches!(
                send_reading(&state, *reading, &log).await,
                QueryReply::Ack(_)
            ));
        }
        let alerts = advisory_lines(&lines);
        assert_eq!(alerts.len(), 13);
        assert!(
            alerts
                .iter()
                .any(|line| line.contains("confidence=medium routing=advisory"))
        );
        assert!(
            alerts
                .iter()
                .any(|line| line.contains("confidence=high routing=advisory"))
        );
        assert!(
            alerts
                .iter()
                .any(|line| line.contains("confidence=low routing=needs_human_inspection"))
        );

        let stored = state.recent_advisories().await.unwrap();
        assert_eq!(stored.len(), 13);
        let first_reading = readings[11];
        let first = &stored[0];
        assert_eq!(
            first.advisory_id,
            format!(
                "advisory-temp-ewma-baseline-1-{}-{}",
                hex(2),
                encode_hex(&first_reading.record.0)
            )
        );
        assert_eq!(first.model_id, "temp-ewma-baseline");
        assert_eq!(first.model_version, 1);
        assert_eq!(first.model_sha256, MODEL_SHA256);
        assert_eq!(first.node.0, [2; 16]);
        assert_eq!(first.record.0, first_reading.record.0);
        assert_eq!(first.score_milli_sigma, 3233);
        assert_eq!(first.confidence, ConfidenceBand::Medium);
        assert_eq!(first.routing, AdvisoryRouting::Advisory);
        assert_eq!(
            first.detail,
            "EWMA 21.98 °C is 3233 milli-sigma from baseline 21.50 °C"
        );
        assert!(first.detected_at_ms > 0);

        let first_alert = alerts
            .iter()
            .find(|line| line.contains(&first.advisory_id))
            .expect("first advisory alert is logged");
        assert_eq!(
            first_alert,
            &format!(
                "Advisory alert advisory_id={} node={} record={} confidence=medium routing=advisory score_milli_sigma=3233",
                first.advisory_id,
                hex(2),
                encode_hex(&first_reading.record.0)
            )
        );

        // The commit line precedes the advisory alert for the same record.
        {
            let lines = lines.lock().unwrap();
            let committed = lines
                .iter()
                .position(|line| {
                    line.contains(&format!(
                        "record={} outcome=new",
                        encode_hex(&first_reading.record.0)
                    ))
                })
                .expect("commit line is logged");
            let alerted = lines
                .iter()
                .position(|line| line == first_alert)
                .expect("alert line is logged");
            assert!(committed < alerted);
        }

        // A duplicate reading is acknowledged but not scored again.
        let duplicate = readings[11];
        let alerts_before = advisory_lines(&lines).len();
        let reply = send_reading(&state, duplicate, &log).await;
        assert!(matches!(reply, QueryReply::Ack(_)));
        assert!(log_has(
            &lines,
            &format!(
                "Committed node={} record={} outcome=duplicate",
                hex(2),
                encode_hex(&duplicate.record.0)
            )
        ));
        assert_eq!(advisory_lines(&lines).len(), alerts_before);
        assert_eq!(state.recent_advisories().await.unwrap().len(), 13);

        // Confidence bands: low routes to human inspection, medium/high to
        // advisory.
        for advisory in &stored {
            match advisory.confidence {
                ConfidenceBand::Low => {
                    assert_eq!(advisory.routing, AdvisoryRouting::NeedsHumanInspection)
                }
                ConfidenceBand::Medium | ConfidenceBand::High => {
                    assert_eq!(advisory.routing, AdvisoryRouting::Advisory)
                }
            }
        }
        let medium = stored
            .iter()
            .filter(|advisory| advisory.confidence == ConfidenceBand::Medium)
            .count();
        let high = stored
            .iter()
            .filter(|advisory| advisory.confidence == ConfidenceBand::High)
            .count();
        let low = stored
            .iter()
            .filter(|advisory| advisory.confidence == ConfidenceBand::Low)
            .count();
        assert_eq!((medium, high, low), (6, 4, 3));
    }

    #[tokio::test]
    async fn advisory_canary_scope_scores_only_the_canary_node() {
        let dir = tempfile::tempdir().unwrap();
        let (log, lines) = recording_logger();
        let state = advisory_sqlite(
            &dir,
            &log,
            Some([2; 16]),
            DEFAULT_READINGS_MAX_ROWS,
            DEFAULT_ADVISORIES_MAX_ROWS,
        );
        let readings = replay_readings();
        let other: Vec<Reading> = readings
            .iter()
            .filter(|reading| reading.node.0 == [3; 16])
            .copied()
            .collect();
        let canary: Vec<Reading> = readings
            .iter()
            .filter(|reading| reading.node.0 == [2; 16])
            .copied()
            .collect();
        assert_eq!((other.len(), canary.len()), (20, 24));

        for reading in &other {
            assert!(matches!(
                send_reading(&state, *reading, &log).await,
                QueryReply::Ack(_)
            ));
        }
        assert_eq!(advisory_lines(&lines).len(), 0);
        assert_eq!(state.recent_advisories().await.unwrap().len(), 0);
        {
            let engine = state.advisory.as_ref().unwrap().engine.lock().unwrap();
            assert_eq!(engine.tracked_nodes(), 0);
        }

        for reading in &canary {
            assert!(matches!(
                send_reading(&state, *reading, &log).await,
                QueryReply::Ack(_)
            ));
        }
        let stored = state.recent_advisories().await.unwrap();
        assert_eq!(stored.len(), 13);
        assert!(stored.iter().all(|advisory| advisory.node.0 == [2; 16]));
        {
            let engine = state.advisory.as_ref().unwrap().engine.lock().unwrap();
            assert_eq!(engine.tracked_nodes(), 1);
            assert!(engine.node_state(&[3; 16]).is_none());
            assert!(engine.node_state(&[2; 16]).is_some());
        }
    }

    #[tokio::test]
    async fn readings_cap_evicts_oldest_and_logs_eviction() {
        let dir = tempfile::tempdir().unwrap();
        let (log, lines) = recording_logger();
        let state = Arc::new(
            FleetState::sqlite(Storage::open(dir.path().join("fleet.db")).unwrap(), false)
                .with_caps(3, DEFAULT_ADVISORIES_MAX_ROWS),
        );
        let readings: Vec<Reading> = (1..=5).map(|record| sample(record, 2000)).collect();
        for reading in &readings {
            assert!(matches!(
                send_reading(&state, *reading, &log).await,
                QueryReply::Ack(_)
            ));
        }
        let storage = state.storage().unwrap();
        assert_eq!(storage.lock().unwrap().count().unwrap(), 3);
        assert_eq!(
            state.recent_readings().await.unwrap(),
            readings[2..].to_vec()
        );
        assert_eq!(
            log_count(&lines, "Evicted readings count=1 (readings max_rows=3)"),
            2
        );

        // A duplicate is acknowledged without evicting or logging again.
        let reply = send_reading(&state, readings[4], &log).await;
        assert!(matches!(reply, QueryReply::Ack(_)));
        assert_eq!(
            log_count(&lines, "Evicted readings count=1 (readings max_rows=3)"),
            2
        );
        assert_eq!(storage.lock().unwrap().count().unwrap(), 3);

        // A lowered cap on restart evicts every row above the new cap.
        let restart_dir = tempfile::tempdir().unwrap();
        let path = restart_dir.path().join("fleet.db");
        {
            let (log, _lines) = recording_logger();
            let state = Arc::new(FleetState::sqlite(Storage::open(&path).unwrap(), false));
            for record in 1..=5u8 {
                assert!(matches!(
                    send_reading(&state, sample(record, 2000), &log).await,
                    QueryReply::Ack(_)
                ));
            }
        }
        let (log, lines) = recording_logger();
        let state = Arc::new(
            FleetState::sqlite(Storage::open(&path).unwrap(), false)
                .with_caps(2, DEFAULT_ADVISORIES_MAX_ROWS),
        );
        assert!(matches!(
            send_reading(&state, sample(6, 2000), &log).await,
            QueryReply::Ack(_)
        ));
        assert_eq!(
            log_count(&lines, "Evicted readings count=4 (readings max_rows=2)"),
            1
        );
        assert_eq!(
            state.recent_readings().await.unwrap(),
            vec![sample(5, 2000), sample(6, 2000)]
        );
    }

    #[tokio::test]
    async fn advisory_cap_evicts_oldest_and_logs_eviction() {
        let dir = tempfile::tempdir().unwrap();
        let (log, lines) = recording_logger();
        let state = advisory_sqlite(&dir, &log, None, DEFAULT_READINGS_MAX_ROWS, 2);
        let readings = node_two_readings();
        for reading in &readings {
            assert!(matches!(
                send_reading(&state, *reading, &log).await,
                QueryReply::Ack(_)
            ));
        }
        let storage = state.storage().unwrap();
        assert_eq!(storage.lock().unwrap().count_advisories().unwrap(), 2);
        // 13 advisories with a 2-row cap: inserts 3..=13 each evict one.
        assert_eq!(
            log_count(&lines, "Evicted advisories count=1 (advisories max_rows=2)"),
            11
        );
        let stored = state.recent_advisories().await.unwrap();
        assert_eq!(stored.len(), 2);
        assert!(
            stored[0]
                .advisory_id
                .ends_with(&format!("-{}", encode_hex(&readings[22].record.0)))
        );
        assert!(
            stored[1]
                .advisory_id
                .ends_with(&format!("-{}", encode_hex(&readings[23].record.0)))
        );

        let (_, _, _, value) = advisories_response(&state).await;
        let advisories = value["advisories"].as_array().unwrap();
        assert_eq!(advisories.len(), 2);
        assert_eq!(advisories[0]["confidence"], "low");
        assert_eq!(advisories[0]["routing"], "needs_human_inspection");
        assert_eq!(advisories[1]["confidence"], "low");
        assert_eq!(advisories[1]["routing"], "needs_human_inspection");
    }

    #[tokio::test]
    async fn advisory_state_persists_across_sqlite_restart_and_ewma_starts_cold() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fleet.db");
        let readings = node_two_readings();
        let stored_before;
        {
            let (log, _lines) = recording_logger();
            let state = Arc::new(
                FleetState::sqlite(Storage::open(&path).unwrap(), false)
                    .with_advisory(Some(loaded_advisory(&log, None))),
            );
            for reading in &readings {
                assert!(matches!(
                    send_reading(&state, *reading, &log).await,
                    QueryReply::Ack(_)
                ));
            }
            stored_before = state.recent_advisories().await.unwrap();
            assert_eq!(stored_before.len(), 13);
            let engine = state.advisory.as_ref().unwrap().engine.lock().unwrap();
            assert_eq!(engine.tracked_nodes(), 1);
        }

        let (log, lines) = recording_logger();
        let state = Arc::new(
            FleetState::sqlite(Storage::open(&path).unwrap(), false)
                .with_advisory(Some(loaded_advisory(&log, None))),
        );
        assert_eq!(state.recent_advisories().await.unwrap(), stored_before);
        let (_, _, _, value) = advisories_response(&state).await;
        assert_eq!(value["enabled"], true);
        assert_eq!(value["advisories"].as_array().unwrap().len(), 13);
        {
            let engine = state.advisory.as_ref().unwrap().engine.lock().unwrap();
            assert_eq!(engine.tracked_nodes(), 0);
        }

        // Replaying a stored record is a duplicate: acknowledged, never
        // re-scored.
        let reply = send_reading(&state, readings[11], &log).await;
        assert!(matches!(reply, QueryReply::Ack(_)));
        assert_eq!(advisory_lines(&lines).len(), 0);
        assert_eq!(state.recent_advisories().await.unwrap(), stored_before);

        // The cold EWMA emits a low-confidence advisory during warmup.
        let anomaly = Reading {
            node: NodeId([2; 16]),
            record: RecordId([0xaa; 16]),
            temperature_centi_c: 2400,
        };
        let reply = send_reading(&state, anomaly, &log).await;
        assert!(matches!(reply, QueryReply::Ack(_)));
        let stored = state.recent_advisories().await.unwrap();
        assert_eq!(stored.len(), 14);
        let warmup = stored.last().unwrap();
        assert_eq!(warmup.confidence, ConfidenceBand::Low);
        assert_eq!(warmup.routing, AdvisoryRouting::NeedsHumanInspection);
        assert_eq!(warmup.record.0, anomaly.record.0);
    }

    #[tokio::test]
    async fn advisory_memory_window_is_bounded_at_128_and_serves_payload() {
        let (log, lines) = recording_logger();
        let state =
            Arc::new(FleetState::memory(false).with_advisory(Some(loaded_advisory(&log, None))));
        for index in 0..150u8 {
            let reading = Reading {
                node: NodeId([2; 16]),
                record: RecordId([index; 16]),
                temperature_centi_c: 2400,
            };
            assert!(matches!(
                send_reading(&state, reading, &log).await,
                QueryReply::Ack(_)
            ));
        }
        assert_eq!(advisory_lines(&lines).len(), 150);
        let stored = state.recent_advisories().await.unwrap();
        assert_eq!(stored.len(), HISTORY_LIMIT);
        assert_eq!(stored.first().unwrap().record.0, [22; 16]);
        assert_eq!(stored.last().unwrap().record.0, [149; 16]);
        assert!(!log_has(&lines, "Evicted advisories"));
        let (_, _, _, value) = advisories_response(&state).await;
        assert_eq!(value["enabled"], true);
        assert_eq!(value["scope"]["kind"], "all");
        assert_eq!(value["advisories"].as_array().unwrap().len(), HISTORY_LIMIT);
    }

    #[tokio::test]
    async fn advisory_storage_failure_keeps_reading_ack_and_logs_failure() {
        let dir = tempfile::tempdir().unwrap();
        let (log, lines) = recording_logger();
        let state = advisory_sqlite(
            &dir,
            &log,
            None,
            DEFAULT_READINGS_MAX_ROWS,
            DEFAULT_ADVISORIES_MAX_ROWS,
        );
        *state.advisory_storage_fault.lock().unwrap() =
            Some("injected advisory storage failure".to_string());
        let readings = node_two_readings();
        for reading in &readings {
            let reply = send_reading(&state, *reading, &log).await;
            assert!(
                matches!(reply, QueryReply::Ack(_)),
                "reading ack survives advisory storage failure"
            );
        }
        assert_eq!(state.recent_readings().await.unwrap().len(), 24);
        let failed: Vec<String> = lines
            .lock()
            .unwrap()
            .iter()
            .filter(|line| line.starts_with("Advisory storage failed "))
            .cloned()
            .collect();
        assert_eq!(failed.len(), 1);
        let first_advisory_id = format!(
            "advisory-temp-ewma-baseline-1-{}-{}",
            hex(2),
            encode_hex(&readings[11].record.0)
        );
        assert_eq!(
            failed[0],
            format!(
                "Advisory storage failed advisory_id={first_advisory_id} detail=injected advisory storage failure"
            )
        );
        assert_eq!(advisory_lines(&lines).len(), 13);
        let stored = state.recent_advisories().await.unwrap();
        assert_eq!(stored.len(), 12);
        assert!(
            stored
                .iter()
                .all(|advisory| advisory.advisory_id != first_advisory_id)
        );
    }

    #[tokio::test]
    async fn advisories_endpoint_serializes_advisory_entries_in_schema_order() {
        let dir = tempfile::tempdir().unwrap();
        let (log, _lines) = recording_logger();
        let state = advisory_sqlite(
            &dir,
            &log,
            None,
            DEFAULT_READINGS_MAX_ROWS,
            DEFAULT_ADVISORIES_MAX_ROWS,
        );
        let readings = node_two_readings();
        for reading in &readings[..12] {
            assert!(matches!(
                send_reading(&state, *reading, &log).await,
                QueryReply::Ack(_)
            ));
        }
        let (_, _, body, value) = advisories_response(&state).await;
        let entry = &value["advisories"][0];
        let expected_id = format!(
            "advisory-temp-ewma-baseline-1-{}-{}",
            hex(2),
            encode_hex(&readings[11].record.0)
        );
        assert_eq!(entry["advisory_id"], expected_id);
        assert_eq!(entry["model_id"], "temp-ewma-baseline");
        assert_eq!(entry["model_version"], 1);
        assert_eq!(entry["model_sha256"], MODEL_SHA256);
        assert_eq!(entry["node"], serde_json::to_value([2u8; 16]).unwrap());
        assert_eq!(
            entry["record"],
            serde_json::to_value(readings[11].record.0).unwrap()
        );
        assert_eq!(entry["score_milli_sigma"], 3233);
        assert_eq!(entry["confidence"], "medium");
        assert_eq!(entry["routing"], "advisory");
        assert_eq!(
            entry["detail"],
            "EWMA 21.98 °C is 3233 milli-sigma from baseline 21.50 °C"
        );
        let detected_at_ms = entry["detected_at_ms"].as_i64().unwrap();
        assert!(detected_at_ms > 0);

        let expected_entry = format!(
            r#"{{"advisory_id":"{expected_id}","model_id":"temp-ewma-baseline","model_version":1,"model_sha256":"{MODEL_SHA256}","node":{},"record":{},"detected_at_ms":{detected_at_ms},"score_milli_sigma":3233,"confidence":"medium","routing":"advisory","detail":"EWMA 21.98 °C is 3233 milli-sigma from baseline 21.50 °C"}}"#,
            serde_json::to_string(&[2u8; 16]).unwrap(),
            serde_json::to_string(&readings[11].record.0).unwrap(),
        );
        assert!(body.contains(&expected_entry), "body: {body}");
    }
}
