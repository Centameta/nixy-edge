//! Receives gateway telemetry, acknowledges durable commits, and exposes a
//! bounded recent history over HTTP backed by SQLite when `--db` is set. Also
//! publishes desired reporting configurations and tracks node-confirmed
//! applied configs, and detects faults of the nodes given with `--device`.

mod faults;

use axum::{
    Json, Router,
    extract::State,
    http::{StatusCode, header::CACHE_CONTROL},
    routing::get,
};
use device_description::Device;
use faults::Watch;
use node_faults::Fault;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    error::Error,
    net::SocketAddr,
    num::NonZeroU32,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use storage::{
    AppliedConfig, DesiredConfig, DesiredResult, IngestOutcome, RejectReason, Storage, StorageError,
};
use tokio::{net::TcpListener, sync::Mutex};
use tower_http::services::ServeDir;
use wire_protocol::{
    Ack, AckRecords, MAX_ACK_RECORDS, Message, NodeId, Reading, ReportingConfig, decode,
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

type SharedState = Arc<FleetState>;
type SharedConfig = Arc<Mutex<ConfigState>>;
/// Sink for fleet-server log lines; production writes each line to stderr.
type Logger = Arc<dyn Fn(&str) + Send + Sync>;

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
}

impl MemoryHistory {
    /// Inserts a deduplicated reading, returning whether it was accepted.
    fn insert(&mut self, reading: Reading) -> bool {
        let key = (reading.node.0, reading.record.0);
        if self.seen.contains(&key) {
            return false;
        }
        if self.readings.len() == HISTORY_LIMIT
            && let Some(evicted) = self.readings.pop_front()
        {
            self.seen.remove(&(evicted.node.0, evicted.record.0));
        }
        self.seen.insert(key);
        self.readings.push_back(reading);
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
    last_received: StdMutex<Option<Instant>>,
    drop_first_ack: bool,
    first_ack_dropped: AtomicBool,
    /// Test-only fault that fails one ingest after `ok_ingests` successes.
    #[cfg(test)]
    ingest_fault: StdMutex<Option<IngestFault>>,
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
            last_received: StdMutex::new(None),
            drop_first_ack,
            first_ack_dropped: AtomicBool::new(false),
            #[cfg(test)]
            ingest_fault: StdMutex::new(None),
        }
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
            let storage = storage.lock().expect("storage mutex poisoned");
            for watch in &mut nodes {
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
                    tokio::task::spawn_blocking(move || {
                        storage
                            .lock()
                            .expect("storage mutex poisoned")
                            .record_fault(&fault)
                    })
                    .await
                    .expect("storage task panicked")?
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
                tokio::task::spawn_blocking(move || {
                    storage
                        .lock()
                        .expect("storage mutex poisoned")
                        .recent_faults(HISTORY_LIMIT)
                })
                .await
                .expect("storage task panicked")
            }
        }
    }

    /// Commits `reading`, refreshing freshness only when a new row is stored.
    async fn ingest(&self, reading: Reading) -> Result<IngestOutcome, StorageError> {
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
                if history.insert(reading) {
                    IngestOutcome::Inserted
                } else {
                    IngestOutcome::Duplicate
                }
            }
            Backend::Sqlite(storage) => {
                let storage = Arc::clone(storage);
                let received_at_ms = now_unix_ms();
                tokio::task::spawn_blocking(move || {
                    storage
                        .lock()
                        .expect("storage mutex poisoned")
                        .ingest(reading, received_at_ms)
                })
                .await
                .expect("storage task panicked")?
            }
        };
        if outcome == IngestOutcome::Inserted {
            self.note_received(Instant::now());
        }
        Ok(outcome)
    }

    /// Returns the most recent readings in ascending insertion order.
    async fn recent_readings(&self) -> Result<Vec<Reading>, StorageError> {
        match &self.backend {
            Backend::Memory(history) => Ok(history.lock().await.readings.iter().copied().collect()),
            Backend::Sqlite(storage) => {
                let storage = Arc::clone(storage);
                tokio::task::spawn_blocking(move || {
                    storage
                        .lock()
                        .expect("storage mutex poisoned")
                        .recent(HISTORY_LIMIT)
                })
                .await
                .expect("storage task panicked")
            }
        }
    }

    fn note_received(&self, received_at: Instant) {
        *self.last_received.lock().expect("freshness mutex poisoned") = Some(received_at);
    }

    fn telemetry_status(&self, now: Instant) -> &'static str {
        match *self.last_received.lock().expect("freshness mutex poisoned") {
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
fn encode_ack(readings: &[Reading]) -> Vec<u8> {
    let node = readings
        .first()
        .expect("a telemetry batch carries at least one reading")
        .node;
    let mut records = AckRecords::new();
    for reading in readings {
        records
            .push(reading.record)
            .expect("a telemetry batch carries at most MAX_ACK_RECORDS readings");
    }
    let mut buffer = [0u8; ACK_FRAME_MAX_LEN];
    encode(&Message::Ack(Ack { node, records }), &mut buffer)
        .expect("the ack buffer holds MAX_ACK_RECORDS record ids")
        .to_vec()
}

/// Formats the `--drop-first-ack` fault line for a dropped batch reply.
fn dropped_ack_line(readings: &[Reading]) -> String {
    let node = encode_hex(
        &readings
            .first()
            .expect("a telemetry batch carries at least one reading")
            .node
            .0,
    );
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
    let outcome = state.ingest(reading).await?;
    if let (Some(watch), Some(next)) = (watch, next) {
        *watch = next;
    }
    log(&format!(
        "Committed node={} record={} outcome={}",
        encode_hex(&reading.node.0),
        encode_hex(&reading.record.0),
        outcome_label(outcome),
    ));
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
        if let Err(error) = commit_and_log(state, *reading, received_at_ms, log).await {
            log(&format!("Storage ingest failed: {error}"));
            return QueryReply::StorageError;
        }
    }
    if state.take_drop_first_ack() {
        log(&dropped_ack_line(&readings));
        return QueryReply::DropAck;
    }
    QueryReply::Ack(encode_ack(&readings))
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
        log: Logger,
    ) -> Result<Self, StorageError> {
        let (desired, applied) = match &storage {
            Some(storage) => {
                let storage = storage.lock().expect("storage mutex poisoned");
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
        let result = tokio::task::spawn_blocking(move || {
            storage
                .lock()
                .expect("storage mutex poisoned")
                .request_desired(node, base_revision, revision, interval_ms, now_ms)
        })
        .await
        .expect("storage task panicked")?;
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
        let new = tokio::task::spawn_blocking(move || {
            storage
                .lock()
                .expect("storage mutex poisoned")
                .record_applied(node, revision, interval_ms, now_ms)
        })
        .await
        .expect("storage task panicked")?;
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
    let applied = state
        .applied
        .values()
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
    Ok(ValidatedGatewayConfig {
        node: NodeId(node_bytes),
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

#[derive(Debug, PartialEq, Eq)]
struct Config {
    addr: SocketAddr,
    db_path: Option<PathBuf>,
    drop_first_ack: bool,
    /// Descriptions of the nodes to watch for faults.
    devices: Vec<PathBuf>,
}

fn parse_config(
    args: impl IntoIterator<Item = String>,
    env_db_path: Option<String>,
) -> Result<Config, String> {
    let mut addr = None;
    let mut db_path = None;
    let mut drop_first_ack = false;
    let mut devices = Vec::new();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        if arg == DB_FLAG {
            let value = args
                .next()
                .ok_or_else(|| format!("{DB_FLAG} requires a database path"))?;
            if value.is_empty() {
                return Err(format!("{DB_FLAG} requires a non-empty database path"));
            }
            db_path = Some(PathBuf::from(value));
        } else if let Some(value) = arg.strip_prefix(DB_INLINE_FLAG) {
            if value.is_empty() {
                return Err(format!("{DB_FLAG} requires a non-empty database path"));
            }
            db_path = Some(PathBuf::from(value));
        } else if arg == DEVICE_FLAG {
            let value = args
                .next()
                .filter(|value| !value.is_empty())
                .ok_or_else(|| format!("{DEVICE_FLAG} requires a device description path"))?;
            devices.push(PathBuf::from(value));
        } else if arg == DROP_FIRST_ACK_FLAG {
            drop_first_ack = true;
        } else if arg.starts_with('-') {
            return Err(format!("unknown fleet-server option: {arg}"));
        } else if addr.is_some() {
            return Err(format!("unexpected fleet-server argument: {arg}"));
        } else {
            addr = Some(
                arg.parse::<SocketAddr>()
                    .map_err(|error| format!("invalid bind address {arg:?}: {error}"))?,
            );
        }
    }
    let db_path = db_path.or_else(|| {
        env_db_path
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
    });
    Ok(Config {
        addr: addr.unwrap_or_else(|| DEFAULT_ADDR.parse().expect("default bind address is valid")),
        db_path,
        drop_first_ack,
        devices,
    })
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
    let config = parse_config(std::env::args().skip(1), std::env::var(DB_PATH_ENV).ok())?;
    let addr = config.addr;
    if !addr.ip().is_loopback() {
        return Err("the bench HTTP API must bind to a loopback address".into());
    }
    // Resolve the dashboard assets before touching the network or Zenoh so a
    // missing directory fails startup immediately with the resolved path.
    let dashboard_dir = resolve_dashboard_dir()?;
    let watches = read_watches(&config.devices)?;
    let state = match config.db_path {
        Some(path) => FleetState::sqlite(Storage::open(&path)?, config.drop_first_ack),
        None => FleetState::memory(config.drop_first_ack),
    };
    let state = Arc::new(state.watch(watches, now_unix_ms())?);
    let log: Logger = Arc::new(|line: &str| eprintln!("{line}"));
    let listener = TcpListener::bind(addr).await?;
    let session = zenoh::open(zenoh::Config::from_env()?).await?;
    let config_publisher = session.declare_publisher(CONFIG_KEY).await?;
    let config = ConfigState::load(
        ConfigPublisher::Zenoh(config_publisher),
        state.storage(),
        Arc::clone(&log),
    )?;
    let config = Arc::new(Mutex::new(config));
    let readings_app = Router::new()
        .route("/readings", get(readings))
        .route("/faults", get(faults))
        .with_state(Arc::clone(&state));
    let config_app = Router::new()
        .route("/config", get(configs).post(post_config))
        .route("/config/desired", get(configs_desired))
        .with_state(Arc::clone(&config));
    let app = Router::new()
        .merge(readings_app)
        .merge(config_app)
        .fallback_service(ServeDir::new(dashboard_dir));
    eprintln!("Fleet HTTP API listening on {}", listener.local_addr()?);

    tokio::select! {
        result = serve_queries(&session, Arc::clone(&state), &log) => result,
        result = ingest_applied(&session, Arc::clone(&config), Arc::clone(&state), &log) => result,
        result = serve_config_queries(&session, Arc::clone(&config), &log) => result,
        () = watch_silence(Arc::clone(&state), &log) => Ok(()),
        result = async { axum::serve(listener, app).await } => Ok(result?),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
        let encoded = encode_ack(&[reading]);
        assert_eq!(encoded.len(), 35);
        assert_eq!(encoded[0], VERSION_V2);
        assert_eq!(decode_v2(&encoded).unwrap(), expected_ack(&[reading]));
        assert_eq!(
            decode(&encoded),
            Err(WireError::UnsupportedVersion(VERSION_V2))
        );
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
        let ack_frame = encode_ack(&[reading]);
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
        let state = ConfigState::load(publisher, None, log).expect("memory config state loads");
        (Arc::new(Mutex::new(state)), published)
    }

    fn sqlite_config_state(
        path: &Path,
        log: Logger,
    ) -> (SharedConfig, Arc<StdMutex<Vec<Vec<u8>>>>) {
        let storage = Arc::new(StdMutex::new(Storage::open(path).expect("storage opens")));
        let (publisher, published) = recording_publisher();
        let state =
            ConfigState::load(publisher, Some(storage), log).expect("sqlite config state loads");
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
    async fn memory_config_state_matches_storage_request_rules() {
        let (log, _lines) = recording_logger();
        let (publisher, published) = recording_publisher();
        let mut state = ConfigState::load(publisher, None, log).unwrap();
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
}
