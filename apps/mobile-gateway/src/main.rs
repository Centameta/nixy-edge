//! `mobile-gateway` binary (M3-7).
//!
//! Ingests node telemetry from Zenoh into the local durable store, spools it to
//! the fleet server with ack-after-commit and exponential retry, caches desired
//! and applied node config from Zenoh, submits queued config requests and
//! reconciles the fleet server replies, and serves the loopback HTTP API plus
//! the PWA static files.

mod config;
mod http;
mod ota;
mod uplink;

#[allow(dead_code)] // Some store query helpers are exercised only by unit tests.
mod store;

use std::error::Error;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use http::{ApiState, LocalStatus};
use ota::OtaState;
use store::{CommitOutcome, Logger, Store, StoreCaps, StoreError};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Notify};
use tokio::time::sleep_until;
use uplink::{Delivery, Gateway, ZenohUplink};
use wire_protocol::{MAX_ACK_RECORDS, Message, decode};

/// Store handle shared between the Zenoh tasks and the HTTP API.
pub(crate) type SharedStore = Arc<Mutex<Store>>;

/// Zenoh key nodes publish v1 `Telemetry` frames on.
const NODE_TELEMETRY_KEY: &str = "bench/nodes/telemetry";
/// Zenoh key the fleet server publishes desired `ReportingConfig` messages on.
const NODE_CONFIG_KEY: &str = "bench/nodes/config";
/// Zenoh key nodes publish confirmed `AppliedConfig` messages on.
const NODE_CONFIG_APPLIED_KEY: &str = "bench/nodes/config-applied";

/// Default durable store path.
const DEFAULT_STORE_PATH: &str = "nixy-mobile.db";
/// Default HTTP bind address (loopback only).
const DEFAULT_ADDR: &str = "127.0.0.1:8083";
/// Default static file directory served for the PWA.
const DEFAULT_UI_DIR: &str = "apps/mobile-ui/dist";
/// Default maximum records per telemetry query.
const DEFAULT_BATCH_MAX: usize = 1;

/// Environment variable names read by [`parse_config`]; empty values are
/// treated as unset so the built-in default applies.
mod env {
    pub const STORE_PATH: &str = "NIXY_MOBILE_STORE";
    pub const STORE_MAX_ROWS: &str = "NIXY_MOBILE_STORE_MAX_ROWS";
    pub const STORE_MAX_BYTES: &str = "NIXY_MOBILE_STORE_MAX_BYTES";
    pub const HISTORY_MAX_ROWS: &str = "NIXY_MOBILE_HISTORY_MAX_ROWS";
    pub const HISTORY_MAX_BYTES: &str = "NIXY_MOBILE_HISTORY_MAX_BYTES";
    pub const BATCH_MAX: &str = "NIXY_MOBILE_BATCH_MAX";
    pub const UI_DIR: &str = "NIXY_MOBILE_UI_DIR";
    pub const OTA_TRUSTED_KEYS: &str = "NIXY_MOBILE_OTA_TRUSTED_KEYS";
    pub const OTA_MAX_BYTES: &str = "NIXY_MOBILE_OTA_MAX_BYTES";
    pub const OTA_CHUNK_SIZE: &str = "NIXY_MOBILE_OTA_CHUNK_SIZE";
}

/// Command-line flags accepted by [`parse_config`].
mod flag {
    pub const STORE: &str = "store";
    pub const STORE_MAX_ROWS: &str = "store-max-rows";
    pub const STORE_MAX_BYTES: &str = "store-max-bytes";
    pub const HISTORY_MAX_ROWS: &str = "history-max-rows";
    pub const HISTORY_MAX_BYTES: &str = "history-max-bytes";
    pub const BATCH_MAX: &str = "batch-max";
    pub const UI_DIR: &str = "ui-dir";
    pub const OTA_TRUSTED_KEYS: &str = "ota-trusted-keys";
    pub const OTA_MAX_BYTES: &str = "ota-max-bytes";
    pub const OTA_CHUNK_SIZE: &str = "ota-chunk-size";
}

/// Configuration resolved from flags, environment, and built-in defaults.
///
/// Flags win over environment; empty values are rejected for flags and treated
/// as unset for environment variables. Unknown flags and unexpected positional
/// arguments are rejected. Bounds: every cap is positive, `--batch-max` is
/// `1..=16`, and the positional `host:port` must be a loopback address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Config {
    /// Durable store path.
    pub store_path: PathBuf,
    /// Maximum pending rows (positive).
    pub store_max_rows: usize,
    /// Maximum pending bytes (positive).
    pub store_max_bytes: usize,
    /// Maximum history rows (positive).
    pub history_max_rows: usize,
    /// Maximum history bytes (positive).
    pub history_max_bytes: usize,
    /// Largest telemetry batch sent in one query (`1..=16`).
    pub batch_max: usize,
    /// Static file directory served for the PWA.
    pub ui_dir: PathBuf,
    /// OTA trusted-key JSON file; `None` disables OTA.
    pub ota_trusted_keys: Option<PathBuf>,
    /// Total cached OTA package-byte cap (`--ota-max-bytes`).
    pub ota_max_bytes: usize,
    /// OTA delivery chunk size in bytes (`--ota-chunk-size`, `1..=65536`).
    pub ota_chunk_size: usize,
    /// Loopback HTTP bind address.
    pub addr: std::net::SocketAddr,
}

/// Environment overrides read by [`parse_config`].
#[derive(Debug, Clone, Default)]
struct Env {
    store_path: Option<String>,
    store_max_rows: Option<String>,
    store_max_bytes: Option<String>,
    history_max_rows: Option<String>,
    history_max_bytes: Option<String>,
    batch_max: Option<String>,
    ui_dir: Option<String>,
    ota_trusted_keys: Option<String>,
    ota_max_bytes: Option<String>,
    ota_chunk_size: Option<String>,
}

impl Env {
    fn from_process() -> Self {
        Self {
            store_path: std::env::var(env::STORE_PATH).ok(),
            store_max_rows: std::env::var(env::STORE_MAX_ROWS).ok(),
            store_max_bytes: std::env::var(env::STORE_MAX_BYTES).ok(),
            history_max_rows: std::env::var(env::HISTORY_MAX_ROWS).ok(),
            history_max_bytes: std::env::var(env::HISTORY_MAX_BYTES).ok(),
            batch_max: std::env::var(env::BATCH_MAX).ok(),
            ui_dir: std::env::var(env::UI_DIR).ok(),
            ota_trusted_keys: std::env::var(env::OTA_TRUSTED_KEYS).ok(),
            ota_max_bytes: std::env::var(env::OTA_MAX_BYTES).ok(),
            ota_chunk_size: std::env::var(env::OTA_CHUNK_SIZE).ok(),
        }
    }
}

/// Parses CLI flags plus environment overrides: flags win over env,
/// empty values are rejected for flags and treated as unset for env,
/// unknown flags and unexpected positionals are rejected, every cap is
/// positive, `--batch-max` is `1..=16`, and the listen address must be
/// loopback.
fn parse_config(args: impl IntoIterator<Item = String>, env: &Env) -> Result<Config, String> {
    let mut pending = PendingConfig::default();
    let args: Vec<String> = args.into_iter().collect();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        index += 1;
        if let Some((flag, value)) = arg.split_once('=') {
            apply_flag(&mut pending, flag.trim_start_matches('-'), value)?;
        } else if let Some(flag) = arg.strip_prefix("--") {
            let value = args
                .get(index)
                .cloned()
                .ok_or_else(|| format!("--{flag} expects a value"))?;
            index += 1;
            apply_flag(&mut pending, flag, &value)?;
        } else if arg.starts_with('-') {
            return Err(format!("unknown mobile-gateway option: {arg}"));
        } else {
            apply_positional(&mut pending, arg)?;
        }
    }
    finish_config(pending, env)
}

/// Parsed but not yet resolved against environment defaults.
#[derive(Debug, Default)]
struct PendingConfig {
    store_path: Option<String>,
    store_max_rows: Option<usize>,
    store_max_bytes: Option<usize>,
    history_max_rows: Option<usize>,
    history_max_bytes: Option<usize>,
    batch_max: Option<usize>,
    ui_dir: Option<String>,
    ota_trusted_keys: Option<String>,
    ota_max_bytes: Option<usize>,
    ota_chunk_size: Option<usize>,
    addr: Option<String>,
}

fn apply_flag(pending: &mut PendingConfig, flag: &str, value: &str) -> Result<(), String> {
    match flag {
        flag::STORE => pending.store_path = Some(require_non_empty(flag, value)?),
        flag::STORE_MAX_ROWS => pending.store_max_rows = Some(parse_positive(flag, value)?),
        flag::STORE_MAX_BYTES => pending.store_max_bytes = Some(parse_positive(flag, value)?),
        flag::HISTORY_MAX_ROWS => pending.history_max_rows = Some(parse_positive(flag, value)?),
        flag::HISTORY_MAX_BYTES => pending.history_max_bytes = Some(parse_positive(flag, value)?),
        flag::BATCH_MAX => pending.batch_max = Some(parse_batch_max(flag, value)?),
        flag::UI_DIR => pending.ui_dir = Some(require_non_empty(flag, value)?),
        flag::OTA_TRUSTED_KEYS => pending.ota_trusted_keys = Some(require_non_empty(flag, value)?),
        flag::OTA_MAX_BYTES => pending.ota_max_bytes = Some(parse_positive(flag, value)?),
        flag::OTA_CHUNK_SIZE => pending.ota_chunk_size = Some(parse_chunk_size(flag, value)?),
        _ => return Err(format!("unknown mobile-gateway option: --{flag}")),
    }
    Ok(())
}

fn apply_positional(pending: &mut PendingConfig, arg: &str) -> Result<(), String> {
    if pending.addr.is_some() {
        return Err(format!("unexpected mobile-gateway argument: {arg}"));
    }
    pending.addr = Some(arg.to_string());
    Ok(())
}

fn finish_config(pending: PendingConfig, env: &Env) -> Result<Config, String> {
    let store_path = PathBuf::from(
        pending
            .store_path
            .as_deref()
            .or(env.store_path.as_deref().filter(|value| !value.is_empty()))
            .unwrap_or(DEFAULT_STORE_PATH),
    );
    let store_max_rows = resolve_cap(
        pending.store_max_rows,
        env.store_max_rows.as_deref(),
        store::DEFAULT_STORE_MAX_ROWS,
        env::STORE_MAX_ROWS,
    )?;
    let store_max_bytes = resolve_cap(
        pending.store_max_bytes,
        env.store_max_bytes.as_deref(),
        store::DEFAULT_STORE_MAX_BYTES,
        env::STORE_MAX_BYTES,
    )?;
    let history_max_rows = resolve_cap(
        pending.history_max_rows,
        env.history_max_rows.as_deref(),
        store::DEFAULT_HISTORY_MAX_ROWS,
        env::HISTORY_MAX_ROWS,
    )?;
    let history_max_bytes = resolve_cap(
        pending.history_max_bytes,
        env.history_max_bytes.as_deref(),
        store::DEFAULT_HISTORY_MAX_BYTES,
        env::HISTORY_MAX_BYTES,
    )?;
    let batch_max = resolve_batch_max(pending.batch_max, env.batch_max.as_deref(), env::BATCH_MAX)?;
    let ui_dir = PathBuf::from(
        pending
            .ui_dir
            .as_deref()
            .or(env.ui_dir.as_deref().filter(|value| !value.is_empty()))
            .unwrap_or(DEFAULT_UI_DIR),
    );
    let ota_trusted_keys = pending
        .ota_trusted_keys
        .as_deref()
        .or(env
            .ota_trusted_keys
            .as_deref()
            .filter(|value| !value.is_empty()))
        .map(PathBuf::from);
    let ota_max_bytes = resolve_cap(
        pending.ota_max_bytes,
        env.ota_max_bytes.as_deref(),
        ota::DEFAULT_OTA_MAX_BYTES,
        env::OTA_MAX_BYTES,
    )?;
    let ota_chunk_size = resolve_chunk_size(
        pending.ota_chunk_size,
        env.ota_chunk_size.as_deref(),
        env::OTA_CHUNK_SIZE,
    )?;
    let addr_string = pending.addr.as_deref().unwrap_or(DEFAULT_ADDR).to_string();
    let addr = addr_string
        .parse::<std::net::SocketAddr>()
        .map_err(|_| format!("invalid mobile-gateway listen address: {addr_string}"))?;
    http::ensure_loopback(addr)?;

    Ok(Config {
        store_path,
        store_max_rows,
        store_max_bytes,
        history_max_rows,
        history_max_bytes,
        batch_max,
        ui_dir,
        ota_trusted_keys,
        ota_max_bytes,
        ota_chunk_size,
        addr,
    })
}

fn require_non_empty(flag: &str, value: &str) -> Result<String, String> {
    if value.is_empty() {
        Err(format!("{flag} requires a non-empty value"))
    } else {
        Ok(value.to_string())
    }
}

fn parse_positive(source: &str, value: &str) -> Result<usize, String> {
    let number: usize = value
        .parse()
        .map_err(|_| format!("{source} expects a positive integer, got {value:?}"))?;
    if number == 0 {
        Err(format!("{source} must be greater than zero"))
    } else {
        Ok(number)
    }
}

fn parse_batch_max(source: &str, value: &str) -> Result<usize, String> {
    let number = parse_positive(source, value)?;
    if number > MAX_ACK_RECORDS {
        Err(format!(
            "{source} must be between 1 and {MAX_ACK_RECORDS}, got {number}"
        ))
    } else {
        Ok(number)
    }
}

fn parse_chunk_size(source: &str, value: &str) -> Result<usize, String> {
    let number = parse_positive(source, value)?;
    if number > ota::MAX_OTA_CHUNK_SIZE {
        Err(format!(
            "{source} must be between 1 and {}, got {number}",
            ota::MAX_OTA_CHUNK_SIZE
        ))
    } else {
        Ok(number)
    }
}

fn resolve_cap(
    flag: Option<usize>,
    env: Option<&str>,
    default: usize,
    env_name: &str,
) -> Result<usize, String> {
    match flag {
        Some(number) => Ok(number),
        None => match env.filter(|value| !value.is_empty()) {
            Some(value) => parse_positive(env_name, value),
            None => Ok(default),
        },
    }
}

fn resolve_batch_max(
    flag: Option<usize>,
    env: Option<&str>,
    env_name: &str,
) -> Result<usize, String> {
    match flag {
        Some(number) => Ok(number),
        None => match env.filter(|value| !value.is_empty()) {
            Some(value) => parse_batch_max(env_name, value),
            None => Ok(DEFAULT_BATCH_MAX),
        },
    }
}

fn resolve_chunk_size(
    flag: Option<usize>,
    env: Option<&str>,
    env_name: &str,
) -> Result<usize, String> {
    match flag {
        Some(number) => Ok(number),
        None => match env.filter(|value| !value.is_empty()) {
            Some(value) => parse_chunk_size(env_name, value),
            None => Ok(ota::DEFAULT_OTA_CHUNK_SIZE),
        },
    }
}

/// Wall-clock Unix milliseconds, used for `acked_at_ms` in the store.
pub(crate) fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

/// Formats the two startup log lines: the relay line and the HTTP bind line.
pub(crate) async fn startup_lines(
    store: &SharedStore,
    batch_max: usize,
    addr: SocketAddr,
) -> Result<Vec<String>, StoreError> {
    let store = store.lock().await;
    let pending = store.pending_count().await?;
    let history = store.history_count().await?;
    Ok(vec![
        format!(
            "Mobile gateway relaying node telemetry through store {} (pending={pending}, history={history}, batch_max={batch_max})",
            store.path().display()
        ),
        format!("Mobile gateway HTTP API listening on {addr}"),
    ])
}

/// Encodes a 16-byte id as lowercase hex.
pub(crate) fn hex(id: &[u8; 16]) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(32);
    for byte in id {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Decodes one Zenoh sample and commits it to the store, logging the outcome.
///
/// Returns `true` only when a new record row was stored; duplicates, rejected
/// oversize payloads, non-telemetry messages, and invalid frames return
/// `false`.
async fn commit_frame(store: &mut Store, log: &Logger, frame: &[u8]) -> Result<bool, StoreError> {
    let received_at_ms = now_unix_ms();
    match decode(frame) {
        Ok(Message::Telemetry(reading)) => {
            let committed_at_ms = now_unix_ms();
            match store
                .commit(
                    &reading.node.0,
                    &reading.record.0,
                    frame,
                    reading.temperature_centi_c,
                    received_at_ms,
                    committed_at_ms,
                )
                .await?
            {
                CommitOutcome::Stored { .. } => {
                    log(&format!(
                        "Spooled node={} record={}",
                        hex(&reading.node.0),
                        hex(&reading.record.0)
                    ));
                    Ok(true)
                }
                CommitOutcome::Duplicate => {
                    log(&format!(
                        "Duplicate node={} record={} ignored",
                        hex(&reading.node.0),
                        hex(&reading.record.0)
                    ));
                    Ok(false)
                }
                // The store logs rejected oversize payloads itself.
                CommitOutcome::Rejected { .. } => Ok(false),
            }
        }
        Ok(_) => {
            log(&format!(
                "Ignoring non-telemetry message on {NODE_TELEMETRY_KEY}"
            ));
            Ok(false)
        }
        Err(error) => {
            log(&format!(
                "Ignoring invalid telemetry on {NODE_TELEMETRY_KEY}: {error}"
            ));
            Ok(false)
        }
    }
}

/// Default subscriber handler used for every Zenoh sample subscription.
type SampleSubscriber =
    zenoh::pubsub::Subscriber<zenoh::handlers::FifoChannelHandler<zenoh::sample::Sample>>;

/// Which config cache a Zenoh subscription feeds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfigKind {
    /// `bench/nodes/config` — desired revisions from the fleet server.
    Desired,
    /// `bench/nodes/config-applied` — node-confirmed applied revisions.
    Applied,
}

impl ConfigKind {
    fn key(self) -> &'static str {
        match self {
            Self::Desired => NODE_CONFIG_KEY,
            Self::Applied => NODE_CONFIG_APPLIED_KEY,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Desired => "desired",
            Self::Applied => "applied",
        }
    }
}

/// Applies one decoded config sample to `config_state`, logging whether the
/// cache changed or the incoming revision was older than the cached one.
async fn apply_config_sample(
    store: &SharedStore,
    kind: ConfigKind,
    message: Message,
    log: &Logger,
) -> Result<bool, StoreError> {
    let config = match (kind, message) {
        (ConfigKind::Desired, Message::DesiredConfig(config))
        | (ConfigKind::Applied, Message::AppliedConfig(config)) => config,
        _ => {
            log(&format!("Ignoring non-config message on {}", kind.key()));
            return Ok(false);
        }
    };
    let node_hex = hex(&config.node.0);
    let revision = i64::from(config.revision.get());
    let interval_ms = i64::from(config.interval_ms.get());
    let updated = {
        let mut guard = store.lock().await;
        if kind == ConfigKind::Desired {
            guard
                .record_desired_config(&config.node.0, revision, interval_ms, now_unix_ms())
                .await?
        } else {
            guard
                .record_applied_config(&config.node.0, revision, interval_ms, now_unix_ms())
                .await?
        }
    };
    if updated {
        log(&format!(
            "Cached {} config node={node_hex} revision={} interval_ms={}",
            kind.label(),
            config.revision.get(),
            config.interval_ms.get()
        ));
    } else {
        log(&format!(
            "Ignoring stale {} config node={node_hex} revision={}",
            kind.label(),
            config.revision.get()
        ));
    }
    Ok(updated)
}

/// Consumes one config subscription until the process exits.
async fn ingest_config_samples(
    subscriber: SampleSubscriber,
    store: SharedStore,
    kind: ConfigKind,
    log: Logger,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    loop {
        let sample = subscriber.recv_async().await?;
        let payload = sample.payload().to_bytes();
        match decode(&payload) {
            Ok(message) => {
                if let Err(error) = apply_config_sample(&store, kind, message, &log).await {
                    log(&format!("Storing {} config failed: {error}", kind.label()));
                }
            }
            Err(error) => log(&format!(
                "Ignoring invalid {} config on {}: {error}",
                kind.label(),
                kind.key()
            )),
        }
    }
}

/// Runs telemetry ingest and oldest-first upload until the process exits.
async fn telemetry_and_upload(
    nodes: SampleSubscriber,
    uplink: ZenohUplink<'_>,
    mut gateway: Gateway,
    log: Logger,
    local_status: Arc<LocalStatus>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let mut retry_at: Option<Instant> = None;
    loop {
        while retry_at.is_none_or(|at| Instant::now() >= at) {
            match gateway.deliver_next(&uplink, Instant::now()).await? {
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
                let payload = sample.payload().to_bytes();
                let stored = {
                    let mut store = gateway.store().lock().await;
                    commit_frame(&mut store, &log, &payload).await?
                };
                if stored {
                    local_status.note_commit(Instant::now());
                }
            }
            () = wait_until(retry_at) => {}
        }
    }
}

/// Runs the config request queue until the process exits.
async fn config_requests(
    session: &zenoh::Session,
    mut queue: config::ConfigQueue,
    wake: Arc<Notify>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let transport = config::ZenohConfigTransport::new(session);
    config::run_queue(&transport, &mut queue, &wake).await?;
    Ok(())
}

/// Runs the gateway until the process exits: serves the HTTP API and PWA,
/// drains the upload and config request queues, ingests telemetry, caches
/// config updates, and runs the OTA delivery task.
async fn run(
    session: zenoh::Session,
    store: SharedStore,
    batch_max: usize,
    addr: SocketAddr,
    ui_dir: PathBuf,
    log: Logger,
    ota_state: Arc<OtaState>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    http::ensure_loopback(addr)?;
    let telemetry = session.declare_subscriber(NODE_TELEMETRY_KEY).await?;
    let desired = session.declare_subscriber(NODE_CONFIG_KEY).await?;
    let applied = session.declare_subscriber(NODE_CONFIG_APPLIED_KEY).await?;
    let uplink = ZenohUplink::new(&session);
    let ota_transport = ota::ZenohOtaTransport::new(&session);
    let ota_wake = ota_state.wake();
    let listener = TcpListener::bind(addr).await?;
    let listen_addr = listener.local_addr()?;
    let local_status = Arc::new(LocalStatus::new());
    let gateway = Gateway::with_shared(Arc::clone(&store), log.clone(), batch_max);
    let caps = store.lock().await.caps();
    let state = ApiState::new(
        Arc::clone(&store),
        Arc::clone(gateway.uplink_status()),
        Arc::clone(&local_status),
        caps,
    )
    .with_ota(Arc::clone(&ota_state));
    let config_wake = state.config_wake();
    let config_queue = config::ConfigQueue::with_shared(
        Arc::clone(&store),
        log.clone(),
        Arc::clone(gateway.uplink_status()),
    );

    for line in startup_lines(&store, gateway.batch_max(), listen_addr).await? {
        log(&line);
    }

    let app = http::router(state, &ui_dir);
    tokio::select! {
        result = axum::serve(listener, app) => {
            result?;
            Ok(())
        }
        result = telemetry_and_upload(telemetry, uplink, gateway, log.clone(), local_status) => result,
        result = ingest_config_samples(desired, Arc::clone(&store), ConfigKind::Desired, log.clone()) => result,
        result = ota::run_delivery_task(
            &ota_transport,
            Arc::clone(&store),
            Arc::clone(&ota_state),
            log.clone(),
            ota_wake,
        ) => result,
        result = ingest_config_samples(applied, store, ConfigKind::Applied, log) => result,
        result = config_requests(&session, config_queue, config_wake) => result,
    }
}

pub(crate) async fn wait_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => {
            sleep_until(tokio::time::Instant::from_std(deadline)).await;
        }
        None => std::future::pending::<()>().await,
    }
}

#[tokio::main(worker_threads = 1)]
async fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    let config = parse_config(std::env::args().skip(1), &Env::from_process())?;
    // Resolve the PWA directory before touching the store or Zenoh so a
    // missing index.html fails startup immediately with the resolved path.
    let ui_dir = http::resolve_ui_dir(&config.ui_dir)?;
    let trust_store = match config.ota_trusted_keys.as_deref() {
        Some(path) => Some(ota::load_trust_store(path)?),
        None => None,
    };
    let ota_state = Arc::new(OtaState::new(
        trust_store,
        config.ota_max_bytes,
        config.ota_chunk_size,
    ));
    let log: Logger = Arc::new(|line| eprintln!("{line}"));
    let store = Store::open(
        &config.store_path,
        StoreCaps {
            max_pending_rows: config.store_max_rows,
            max_pending_bytes: config.store_max_bytes,
            max_history_rows: config.history_max_rows,
            max_history_bytes: config.history_max_bytes,
        },
        log.clone(),
    )
    .await?;
    let store: SharedStore = Arc::new(Mutex::new(store));
    let session = zenoh::open(zenoh::Config::from_env()?).await?;
    run(
        session,
        store,
        config.batch_max,
        config.addr,
        ui_dir,
        log,
        ota_state,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use store::{CommitOutcome, StoreCaps};
    use wire_protocol::{Message, NodeId, Reading, RecordId, encode};

    const NODE: NodeId = NodeId([1; 16]);

    fn record(byte: u8) -> RecordId {
        RecordId([byte; 16])
    }

    fn env() -> Env {
        Env::default()
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|argument| argument.to_string()).collect()
    }

    fn telemetry_frame(record: RecordId, temperature_centi_c: i16) -> Vec<u8> {
        let mut buffer = [0u8; 64];
        let encoded = encode(
            &Message::Telemetry(Reading {
                node: NODE,
                record,
                temperature_centi_c,
            }),
            &mut buffer,
        )
        .expect("telemetry frame fits");
        encoded.to_vec()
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

    fn log_capture() -> (Logger, Arc<std::sync::Mutex<Vec<String>>>) {
        let lines = Arc::new(std::sync::Mutex::new(Vec::new()));
        let value = lines.clone();
        (
            Arc::new(move |line| value.lock().unwrap().push(line.to_string())),
            lines,
        )
    }

    #[test]
    fn defaults_use_repository_local_values() {
        let config = parse_config(args(&[]), &env()).expect("defaults parse");
        assert_eq!(config.store_path, PathBuf::from(DEFAULT_STORE_PATH));
        assert_eq!(config.store_max_rows, store::DEFAULT_STORE_MAX_ROWS);
        assert_eq!(config.store_max_bytes, store::DEFAULT_STORE_MAX_BYTES);
        assert_eq!(config.history_max_rows, store::DEFAULT_HISTORY_MAX_ROWS);
        assert_eq!(config.history_max_bytes, store::DEFAULT_HISTORY_MAX_BYTES);
        assert_eq!(config.batch_max, 1);
        assert_eq!(config.ui_dir, PathBuf::from(DEFAULT_UI_DIR));
        assert_eq!(
            config.addr,
            "127.0.0.1:8083".parse::<std::net::SocketAddr>().unwrap()
        );
    }

    #[test]
    fn environment_values_are_used_for_every_option() {
        let mut env = env();
        env.store_path = Some("env.db".to_string());
        env.store_max_rows = Some("11".to_string());
        env.store_max_bytes = Some("22".to_string());
        env.history_max_rows = Some("33".to_string());
        env.history_max_bytes = Some("44".to_string());
        env.batch_max = Some("7".to_string());
        env.ui_dir = Some("env/dist".to_string());
        let config = parse_config(args(&[]), &env).expect("env parses");
        assert_eq!(config.store_path, PathBuf::from("env.db"));
        assert_eq!(config.store_max_rows, 11);
        assert_eq!(config.store_max_bytes, 22);
        assert_eq!(config.history_max_rows, 33);
        assert_eq!(config.history_max_bytes, 44);
        assert_eq!(config.batch_max, 7);
        assert_eq!(config.ui_dir, PathBuf::from("env/dist"));
    }

    #[test]
    fn flag_wins_over_environment() {
        let mut env = env();
        env.store_path = Some("env.db".to_string());
        env.store_max_rows = Some("not-a-number".to_string());
        env.store_max_bytes = Some("0".to_string());
        env.history_max_rows = Some("bad".to_string());
        env.history_max_bytes = Some("0".to_string());
        env.batch_max = Some("99".to_string());
        env.ui_dir = Some("env/dist".to_string());
        let config = parse_config(
            args(&[
                "--store",
                "flag.db",
                "--store-max-rows=5",
                "--store-max-bytes",
                "6",
                "--history-max-rows",
                "7",
                "--history-max-bytes=8",
                "--batch-max",
                "9",
                "--ui-dir",
                "flag/dist",
                "127.0.0.1:9001",
            ]),
            &env,
        )
        .expect("flag wins even over invalid env");
        assert_eq!(config.store_path, PathBuf::from("flag.db"));
        assert_eq!(config.store_max_rows, 5);
        assert_eq!(config.store_max_bytes, 6);
        assert_eq!(config.history_max_rows, 7);
        assert_eq!(config.history_max_bytes, 8);
        assert_eq!(config.batch_max, 9);
        assert_eq!(config.ui_dir, PathBuf::from("flag/dist"));
        assert_eq!(
            config.addr,
            "127.0.0.1:9001".parse::<std::net::SocketAddr>().unwrap()
        );
    }

    #[test]
    fn env_falls_back_to_defaults() {
        let mut env = env();
        env.store_max_rows = Some("777".to_string());
        env.history_max_bytes = Some("333".to_string());
        let config = parse_config(args(&[]), &env).expect("env parses");
        assert_eq!(config.store_max_rows, 777);
        assert_eq!(config.history_max_bytes, 333);
        assert_eq!(config.store_max_bytes, store::DEFAULT_STORE_MAX_BYTES);
        assert_eq!(config.batch_max, 1);
    }

    #[test]
    fn empty_environment_values_are_treated_as_unset() {
        let mut env = env();
        env.store_path = Some(String::new());
        env.store_max_rows = Some(String::new());
        env.store_max_bytes = Some(String::new());
        env.history_max_rows = Some(String::new());
        env.history_max_bytes = Some(String::new());
        env.batch_max = Some(String::new());
        env.ui_dir = Some(String::new());
        let config = parse_config(args(&[]), &env).expect("empty env falls back");
        assert_eq!(config.store_path, PathBuf::from(DEFAULT_STORE_PATH));
        assert_eq!(config.store_max_rows, store::DEFAULT_STORE_MAX_ROWS);
        assert_eq!(config.store_max_bytes, store::DEFAULT_STORE_MAX_BYTES);
        assert_eq!(config.history_max_rows, store::DEFAULT_HISTORY_MAX_ROWS);
        assert_eq!(config.history_max_bytes, store::DEFAULT_HISTORY_MAX_BYTES);
        assert_eq!(config.batch_max, 1);
        assert_eq!(config.ui_dir, PathBuf::from(DEFAULT_UI_DIR));
    }

    #[test]
    fn inline_flag_forms_work() {
        let config = parse_config(
            args(&[
                "--store=inline.db",
                "--batch-max=16",
                "--ui-dir=inline/dist",
            ]),
            &env(),
        )
        .expect("inline parses");
        assert_eq!(config.store_path, PathBuf::from("inline.db"));
        assert_eq!(config.batch_max, 16);
        assert_eq!(config.ui_dir, PathBuf::from("inline/dist"));
    }

    #[test]
    fn batch_max_bounds_are_enforced() {
        assert!(parse_config(args(&["--batch-max", "0"]), &env()).is_err());
        assert!(parse_config(args(&["--batch-max=17"]), &env()).is_err());
        assert!(parse_config(args(&["--batch-max=-1"]), &env()).is_err());
        assert!(parse_config(args(&["--batch-max", "abc"]), &env()).is_err());
        assert!(parse_config(args(&["--batch-max", "1"]), &env()).is_ok());
        assert!(parse_config(args(&["--batch-max", "16"]), &env()).is_ok());

        let mut env = env();
        env.batch_max = Some("0".to_string());
        assert!(parse_config(args(&[]), &env).is_err());
        env.batch_max = Some("17".to_string());
        assert!(parse_config(args(&[]), &env).is_err());
        env.batch_max = Some("abc".to_string());
        assert!(parse_config(args(&[]), &env).is_err());
        env.batch_max = Some("16".to_string());
        assert_eq!(parse_config(args(&[]), &env).unwrap().batch_max, 16);
    }

    #[test]
    fn positive_caps_are_enforced() {
        assert!(parse_config(args(&["--store-max-rows", "0"]), &env()).is_err());
        assert!(parse_config(args(&["--store-max-bytes=0"]), &env()).is_err());
        assert!(parse_config(args(&["--history-max-rows", "0"]), &env()).is_err());
        assert!(parse_config(args(&["--history-max-bytes=0"]), &env()).is_err());
        assert!(parse_config(args(&["--store-max-rows", "1"]), &env()).is_ok());

        let mut env = env();
        env.store_max_rows = Some("0".to_string());
        assert!(parse_config(args(&[]), &env).is_err());
        env = Env::default();
        env.store_max_rows = Some("abc".to_string());
        assert!(parse_config(args(&[]), &env).is_err());
        env = Env::default();
        env.store_max_bytes = Some("0".to_string());
        assert!(parse_config(args(&[]), &env).is_err());
        env = Env::default();
        env.history_max_rows = Some("abc".to_string());
        assert!(parse_config(args(&[]), &env).is_err());
        env = Env::default();
        env.history_max_bytes = Some("0".to_string());
        assert!(parse_config(args(&[]), &env).is_err());
    }

    #[test]
    fn empty_flag_values_are_rejected() {
        assert!(parse_config(args(&["--store", ""]), &env()).is_err());
        assert!(parse_config(args(&["--store="]), &env()).is_err());
        assert!(parse_config(args(&["--store-max-rows", ""]), &env()).is_err());
        assert!(parse_config(args(&["--store-max-rows="]), &env()).is_err());
        assert!(parse_config(args(&["--store-max-bytes", ""]), &env()).is_err());
        assert!(parse_config(args(&["--history-max-rows="]), &env()).is_err());
        assert!(parse_config(args(&["--history-max-bytes", ""]), &env()).is_err());
        assert!(parse_config(args(&["--ui-dir", ""]), &env()).is_err());
        assert!(parse_config(args(&["--ui-dir="]), &env()).is_err());
        assert!(parse_config(args(&["--batch-max", ""]), &env()).is_err());
        assert!(parse_config(args(&["--batch-max="]), &env()).is_err());
    }

    #[test]
    fn unknown_flags_and_extra_positionals_are_rejected() {
        assert!(parse_config(args(&["--bogus", "x"]), &env()).is_err());
        assert!(parse_config(args(&["--bogus=x"]), &env()).is_err());
        assert!(parse_config(args(&["127.0.0.1:8083", "extra"]), &env()).is_err());
        assert!(parse_config(args(&["-x"]), &env()).is_err());
    }

    #[test]
    fn only_loopback_addresses_are_accepted() {
        assert!(parse_config(args(&["192.168.1.5:8083"]), &env()).is_err());
        assert!(parse_config(args(&["0.0.0.0:8083"]), &env()).is_err());
        assert!(parse_config(args(&["[::]:8083"]), &env()).is_err());
        assert!(parse_config(args(&["localhost:8083"]), &env()).is_err());
        assert!(parse_config(args(&["not-an-address"]), &env()).is_err());
        assert!(parse_config(args(&["127.0.0.1:8083"]), &env()).is_ok());
        assert!(parse_config(args(&["[::1]:9000"]), &env()).is_ok());
        let config = parse_config(args(&["[::1]:9000"]), &env()).unwrap();
        assert_eq!(
            config.addr,
            "[::1]:9000".parse::<std::net::SocketAddr>().unwrap()
        );
    }

    #[test]
    fn positional_address_overrides_default() {
        let config = parse_config(args(&["127.0.0.1:9000"]), &env()).unwrap();
        assert_eq!(
            config.addr,
            "127.0.0.1:9000".parse::<std::net::SocketAddr>().unwrap()
        );
    }

    #[tokio::test]
    async fn startup_log_line_format() {
        let dir = temp_store();
        let mut store = open_store(&dir).await;
        commit(&mut store, record(0xa1), 21, now_unix_ms(), now_unix_ms()).await;
        commit(&mut store, record(0xa2), 22, now_unix_ms(), now_unix_ms()).await;
        store
            .ack(&NODE.0, &record(0xa1).0, now_unix_ms())
            .await
            .expect("ack");
        let path = store.path().to_path_buf();
        let store: SharedStore = Arc::new(Mutex::new(store));

        let lines = startup_lines(&store, 4, "127.0.0.1:8083".parse().unwrap())
            .await
            .expect("lines");
        assert_eq!(
            lines[0],
            format!(
                "Mobile gateway relaying node telemetry through store {} (pending=1, history=1, batch_max=4)",
                path.display()
            )
        );
        assert_eq!(
            lines[1],
            "Mobile gateway HTTP API listening on 127.0.0.1:8083"
        );
    }

    #[tokio::test]
    async fn startup_log_line_format_on_empty_store() {
        let dir = temp_store();
        let store = open_store(&dir).await;
        let path = store.path().to_path_buf();
        let store: SharedStore = Arc::new(Mutex::new(store));
        let lines = startup_lines(&store, 1, "[::1]:9000".parse().unwrap())
            .await
            .expect("lines");
        assert_eq!(
            lines[0],
            format!(
                "Mobile gateway relaying node telemetry through store {} (pending=0, history=0, batch_max=1)",
                path.display()
            )
        );
        assert_eq!(lines[1], "Mobile gateway HTTP API listening on [::1]:9000");
    }

    #[tokio::test]
    async fn spool_and_duplicate_logging() {
        let dir = temp_store();
        let (log, lines) = log_capture();
        let mut store = Store::open(
            dir.path().join("mobile.db"),
            StoreCaps::default(),
            log.clone(),
        )
        .await
        .expect("store opens");
        let frame = telemetry_frame(record(0xa1), 21);

        assert!(
            commit_frame(&mut store, &log, &frame)
                .await
                .expect("first commit")
        );
        assert_eq!(store.pending_count().await.expect("pending"), 1);

        assert!(
            !commit_frame(&mut store, &log, &frame)
                .await
                .expect("duplicate commit")
        );
        assert_eq!(store.pending_count().await.expect("pending"), 1);

        let lines = lines.lock().unwrap().clone();
        let node_hex = "01010101010101010101010101010101";
        let record_hex = "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1";
        assert!(lines.iter().any(|line| {
            line.as_str() == format!("Spooled node={node_hex} record={record_hex}")
        }));
        assert!(lines.iter().any(|line| {
            line.as_str() == format!("Duplicate node={node_hex} record={record_hex} ignored")
        }));
    }

    #[tokio::test]
    async fn invalid_and_non_telemetry_frames_are_dropped_and_logged() {
        let dir = temp_store();
        let (log, lines) = log_capture();
        let mut store = Store::open(
            dir.path().join("mobile.db"),
            StoreCaps::default(),
            log.clone(),
        )
        .await
        .expect("store opens");
        let invalid = b"not a frame at all";
        let desired_config = Message::DesiredConfig(wire_protocol::ReportingConfig {
            node: NODE,
            revision: std::num::NonZeroU32::new(1).unwrap(),
            interval_ms: std::num::NonZeroU32::new(1000).unwrap(),
        });
        let mut buffer = [0u8; 64];
        let encoded = encode(&desired_config, &mut buffer).unwrap().to_vec();

        commit_frame(&mut store, &log, invalid)
            .await
            .expect("invalid frame");
        commit_frame(&mut store, &log, &encoded)
            .await
            .expect("non-telemetry frame");

        let lines = lines.lock().unwrap().clone();
        assert!(lines.iter().any(|line| {
            line.starts_with("Ignoring invalid telemetry on bench/nodes/telemetry:")
        }));
        assert!(
            lines
                .iter()
                .any(|line| { line == "Ignoring non-telemetry message on bench/nodes/telemetry" })
        );
        assert_eq!(store.pending_count().await.expect("pending count"), 0);
    }

    fn reporting_config(revision: u32, interval_ms: u32) -> wire_protocol::ReportingConfig {
        wire_protocol::ReportingConfig {
            node: NODE,
            revision: std::num::NonZeroU32::new(revision).unwrap(),
            interval_ms: std::num::NonZeroU32::new(interval_ms).unwrap(),
        }
    }

    #[tokio::test]
    async fn config_samples_update_cache_and_ignore_older_revisions() {
        let dir = temp_store();
        let store: SharedStore = Arc::new(Mutex::new(open_store(&dir).await));
        let (log, lines) = log_capture();

        assert!(
            apply_config_sample(
                &store,
                ConfigKind::Desired,
                Message::DesiredConfig(reporting_config(2, 500)),
                &log
            )
            .await
            .expect("desired 2")
        );
        assert!(
            !apply_config_sample(
                &store,
                ConfigKind::Desired,
                Message::DesiredConfig(reporting_config(1, 1000)),
                &log
            )
            .await
            .expect("stale desired 1")
        );
        assert!(
            apply_config_sample(
                &store,
                ConfigKind::Applied,
                Message::AppliedConfig(reporting_config(3, 250)),
                &log
            )
            .await
            .expect("applied 3")
        );
        assert!(
            !apply_config_sample(
                &store,
                ConfigKind::Applied,
                Message::AppliedConfig(reporting_config(2, 1000)),
                &log
            )
            .await
            .expect("stale applied 2")
        );

        let state = store.lock().await.config_state().await.expect("state");
        assert_eq!(state.len(), 1);
        assert_eq!(state[0].node_id, NODE.0);
        assert_eq!(state[0].desired_revision, Some(2));
        assert_eq!(state[0].desired_interval_ms, Some(500));
        assert_eq!(state[0].applied_revision, Some(3));
        assert_eq!(state[0].applied_interval_ms, Some(250));

        let lines = lines.lock().unwrap().clone();
        assert!(lines.iter().any(|line| {
            line == "Cached desired config node=01010101010101010101010101010101 revision=2 interval_ms=500"
        }));
        assert!(lines.iter().any(|line| {
            line == "Ignoring stale desired config node=01010101010101010101010101010101 revision=1"
        }));
        assert!(lines.iter().any(|line| {
            line == "Cached applied config node=01010101010101010101010101010101 revision=3 interval_ms=250"
        }));
        assert!(lines.iter().any(|line| {
            line == "Ignoring stale applied config node=01010101010101010101010101010101 revision=2"
        }));
    }

    #[tokio::test]
    async fn non_config_messages_are_ignored_without_touching_cache() {
        let dir = temp_store();
        let store: SharedStore = Arc::new(Mutex::new(open_store(&dir).await));
        let (log, lines) = log_capture();

        let applied_on_desired_key = Message::AppliedConfig(reporting_config(1, 1000));
        assert!(
            !apply_config_sample(&store, ConfigKind::Desired, applied_on_desired_key, &log)
                .await
                .expect("non-config message")
        );
        assert!(store.lock().await.config_state().await.unwrap().is_empty());
        let lines = lines.lock().unwrap().clone();
        assert!(
            lines
                .iter()
                .any(|line| line == "Ignoring non-config message on bench/nodes/config")
        );
    }

    async fn commit(
        store: &mut Store,
        record: RecordId,
        temperature_centi_c: i16,
        received_at_ms: i64,
        committed_at_ms: i64,
    ) -> CommitOutcome {
        let frame = telemetry_frame(record, temperature_centi_c);
        store
            .commit(
                &NODE.0,
                &record.0,
                &frame,
                temperature_centi_c,
                received_at_ms,
                committed_at_ms,
            )
            .await
            .expect("commit")
    }

    #[test]
    fn ota_defaults_are_disabled_with_documented_caps() {
        let config = parse_config(args(&[]), &env()).expect("defaults parse");
        assert_eq!(config.ota_trusted_keys, None);
        assert_eq!(config.ota_max_bytes, 67_108_864);
        assert_eq!(config.ota_chunk_size, 16_384);
        assert_eq!(config.ota_max_bytes, ota::DEFAULT_OTA_MAX_BYTES);
        assert_eq!(config.ota_chunk_size, ota::DEFAULT_OTA_CHUNK_SIZE);
    }

    #[test]
    fn ota_flags_env_and_bounds_parse() {
        let mut env_values = env();
        env_values.ota_trusted_keys = Some("env-keys.json".to_string());
        env_values.ota_max_bytes = Some("2048".to_string());
        env_values.ota_chunk_size = Some("4096".to_string());
        let config = parse_config(args(&[]), &env_values).expect("env parses");
        assert_eq!(
            config.ota_trusted_keys,
            Some(PathBuf::from("env-keys.json"))
        );
        assert_eq!(config.ota_max_bytes, 2048);
        assert_eq!(config.ota_chunk_size, 4096);

        // Flags win over environment, including invalid environment values.
        let mut bad_env = env_values.clone();
        bad_env.ota_max_bytes = Some("not-a-number".to_string());
        bad_env.ota_chunk_size = Some("65537".to_string());
        let config = parse_config(
            args(&[
                "--ota-trusted-keys",
                "flag-keys.json",
                "--ota-max-bytes",
                "4096",
                "--ota-chunk-size=8192",
            ]),
            &bad_env,
        )
        .expect("flags parse");
        assert_eq!(
            config.ota_trusted_keys,
            Some(PathBuf::from("flag-keys.json"))
        );
        assert_eq!(config.ota_max_bytes, 4096);
        assert_eq!(config.ota_chunk_size, 8192);

        let config = parse_config(
            args(&[
                "--ota-trusted-keys=inline.json",
                "--ota-max-bytes=1",
                "--ota-chunk-size=1",
            ]),
            &env(),
        )
        .expect("inline parses");
        assert_eq!(config.ota_trusted_keys, Some(PathBuf::from("inline.json")));
        assert_eq!(config.ota_max_bytes, 1);
        assert_eq!(config.ota_chunk_size, 1);
        assert_eq!(
            parse_config(args(&["--ota-chunk-size", "65536"]), &env())
                .expect("max chunk")
                .ota_chunk_size,
            65536
        );

        for bad in [
            args(&["--ota-chunk-size", "0"]),
            args(&["--ota-chunk-size", "65537"]),
            args(&["--ota-chunk-size", "abc"]),
            args(&["--ota-max-bytes", "0"]),
            args(&["--ota-max-bytes", "-1"]),
            args(&["--ota-max-bytes", "abc"]),
            args(&["--ota-trusted-keys", ""]),
            args(&["--ota-trusted-keys="]),
        ] {
            assert!(parse_config(bad, &env()).is_err());
        }
        for (max_bytes, chunk_size) in [
            ("0", "1"),
            ("1", "0"),
            ("1", "65537"),
            ("1", "abc"),
            ("x", "1"),
        ] {
            let mut invalid_env = env();
            invalid_env.ota_max_bytes = Some(max_bytes.to_string());
            invalid_env.ota_chunk_size = Some(chunk_size.to_string());
            assert!(
                parse_config(args(&[]), &invalid_env).is_err(),
                "env max_bytes={max_bytes} chunk_size={chunk_size}"
            );
        }

        let mut empty_env = env();
        empty_env.ota_trusted_keys = Some(String::new());
        empty_env.ota_max_bytes = Some(String::new());
        empty_env.ota_chunk_size = Some(String::new());
        let config = parse_config(args(&[]), &empty_env).expect("empty env unset");
        assert_eq!(config.ota_trusted_keys, None);
        assert_eq!(config.ota_max_bytes, ota::DEFAULT_OTA_MAX_BYTES);
        assert_eq!(config.ota_chunk_size, ota::DEFAULT_OTA_CHUNK_SIZE);
    }
}
