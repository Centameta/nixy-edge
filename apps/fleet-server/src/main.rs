//! Receives gateway telemetry and exposes a bounded history over HTTP, optionally
//! backed by an append-only file so readings survive restarts. Also publishes
//! desired reporting configurations and tracks node-confirmed applied configs.

mod history_store;

use axum::{
    Json, Router,
    extract::State,
    http::{StatusCode, header::CACHE_CONTROL},
    routing::get,
};
use history_store::HistoryStore;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    error::Error,
    net::SocketAddr,
    num::NonZeroU32,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{net::TcpListener, sync::Mutex};
use tower_http::services::ServeDir;
use wire_protocol::{Message, NodeId, Reading, ReportingConfig, decode, encode};

const HISTORY_LIMIT: usize = 128;
const STALE_AFTER: Duration = Duration::from_secs(5);
const DEFAULT_ADDR: &str = "127.0.0.1:8080";
const HISTORY_FILE_FLAG: &str = "--history-file";
const HISTORY_PATH_ENV: &str = "NIXY_HISTORY_PATH";
/// Environment variable that overrides the repository root for locating the dashboard.
const NIXY_ROOT_ENV: &str = "NIXY_ROOT";
/// Zenoh key on which the fleet server publishes desired `ReportingConfig` messages.
const CONFIG_KEY: &str = "bench/nodes/config";
/// Zenoh key on which nodes publish confirmed `AppliedConfig` messages.
const APPLIED_CONFIG_KEY: &str = "bench/nodes/config-applied";
type SharedHistory = Arc<Mutex<History>>;
type SharedConfig = Arc<Mutex<ConfigState>>;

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

#[derive(Default)]
struct History {
    readings: VecDeque<Reading>,
    seen: BTreeSet<([u8; 16], [u8; 16])>,
    last_received: Option<Instant>,
    store: Option<HistoryStore>,
}

impl History {
    /// Builds a history from previously loaded readings without re-appending them.
    fn with_store(store: HistoryStore, loaded: impl IntoIterator<Item = Reading>) -> Self {
        let mut history = Self {
            store: Some(store),
            ..Self::default()
        };
        for reading in loaded {
            history.insert(reading);
        }
        history
    }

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

    fn record(&mut self, reading: Reading, received_at: Instant) {
        if !self.insert(reading) {
            return;
        }
        self.last_received = Some(received_at);
        if let Some(store) = &mut self.store
            && let Err(error) = store.append(&reading)
        {
            eprintln!(
                "Failed to append reading to history file {}: {error}",
                store.path().display()
            );
        }
    }

    fn telemetry_status(&self, now: Instant) -> &'static str {
        match self.last_received {
            None => "waiting",
            Some(received_at) if now.duration_since(received_at) >= STALE_AFTER => "stale",
            Some(_) => "live",
        }
    }
}

struct ConfigState {
    publisher: zenoh::pubsub::Publisher<'static>,
    applied: BTreeMap<[u8; 16], ReportingConfig>,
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

/// Keeps the newest confirmed revision for each node.
fn record_applied(applied: &mut BTreeMap<[u8; 16], ReportingConfig>, config: ReportingConfig) {
    match applied.get(&config.node.0) {
        Some(existing) if config.revision < existing.revision => {}
        _ => {
            applied.insert(config.node.0, config);
        }
    }
}

async fn post_config(
    State(config): State<SharedConfig>,
    Json(payload): Json<ConfigPayload>,
) -> Result<Json<ConfigPayload>, (StatusCode, String)> {
    let desired = payload
        .into_reporting_config()
        .map_err(|message| (StatusCode::BAD_REQUEST, message.to_string()))?;
    let mut buffer = [0; 64];
    let bytes = encode(&Message::DesiredConfig(desired), &mut buffer).map_err(|error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to encode desired config: {error}"),
        )
    })?;
    let state = config.lock().await;
    state.publisher.put(bytes).await.map_err(|error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to publish desired config: {error}"),
        )
    })?;
    Ok(Json(ConfigPayload::from(desired)))
}

async fn configs(State(config): State<SharedConfig>) -> impl axum::response::IntoResponse {
    let state = config.lock().await;
    let applied = state
        .applied
        .values()
        .copied()
        .map(ConfigPayload::from)
        .collect::<Vec<_>>();
    ([(CACHE_CONTROL.as_str(), "no-store")], Json(applied))
}

async fn ingest_applied(
    session: &zenoh::Session,
    config: SharedConfig,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let subscriber = session.declare_subscriber(APPLIED_CONFIG_KEY).await?;
    loop {
        let sample = subscriber.recv_async().await?;
        match decode(&sample.payload().to_bytes()) {
            Ok(Message::AppliedConfig(applied)) => {
                let mut state = config.lock().await;
                record_applied(&mut state.applied, applied);
            }
            Ok(_) => eprintln!("Ignoring non-config message on {}", sample.key_expr()),
            Err(error) => eprintln!(
                "Ignoring invalid applied config on {}: {error}",
                sample.key_expr()
            ),
        }
    }
}

async fn ingest(
    session: &zenoh::Session,
    history: SharedHistory,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let subscriber = session
        .declare_subscriber("bench/gateway/telemetry")
        .await?;

    loop {
        let sample = subscriber.recv_async().await?;
        match decode(&sample.payload().to_bytes()) {
            Ok(Message::Telemetry(reading)) => {
                history.lock().await.record(reading, Instant::now());
            }
            Ok(_) => eprintln!("Ignoring non-telemetry message on {}", sample.key_expr()),
            Err(error) => eprintln!(
                "Ignoring invalid telemetry on {}: {error}",
                sample.key_expr()
            ),
        }
    }
}

async fn readings(State(history): State<SharedHistory>) -> impl axum::response::IntoResponse {
    let history = history.lock().await;
    (
        [
            (CACHE_CONTROL.as_str(), "no-store"),
            (
                "x-telemetry-status",
                history.telemetry_status(Instant::now()),
            ),
        ],
        Json(history.readings.iter().copied().collect::<Vec<_>>()),
    )
}

#[derive(Debug, PartialEq, Eq)]
struct Config {
    addr: SocketAddr,
    history_path: Option<PathBuf>,
}

fn parse_config(
    args: impl IntoIterator<Item = String>,
    env_history_path: Option<String>,
) -> Result<Config, String> {
    let mut addr = None;
    let mut history_path = None;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        if arg == HISTORY_FILE_FLAG {
            let value = args
                .next()
                .ok_or_else(|| format!("{HISTORY_FILE_FLAG} requires a file path"))?;
            if value.is_empty() {
                return Err(format!(
                    "{HISTORY_FILE_FLAG} requires a non-empty file path"
                ));
            }
            history_path = Some(PathBuf::from(value));
        } else if let Some(value) = arg.strip_prefix("--history-file=") {
            if value.is_empty() {
                return Err(format!(
                    "{HISTORY_FILE_FLAG} requires a non-empty file path"
                ));
            }
            history_path = Some(PathBuf::from(value));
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
    let history_path = history_path.or_else(|| {
        env_history_path
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
    });
    Ok(Config {
        addr: addr.unwrap_or_else(|| DEFAULT_ADDR.parse().expect("default bind address is valid")),
        history_path,
    })
}

#[tokio::main(worker_threads = 1)]
async fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    let config = parse_config(
        std::env::args().skip(1),
        std::env::var(HISTORY_PATH_ENV).ok(),
    )?;
    let addr = config.addr;
    if !addr.ip().is_loopback() {
        return Err("the bench HTTP API must bind to a loopback address".into());
    }
    // Resolve the dashboard assets before touching the network or Zenoh so a
    // missing directory fails startup immediately with the resolved path.
    let dashboard_dir = resolve_dashboard_dir()?;
    let history = match config.history_path {
        Some(path) => {
            let (store, loaded) = HistoryStore::open(&path, HISTORY_LIMIT)?;
            History::with_store(store, loaded)
        }
        None => History::default(),
    };
    let listener = TcpListener::bind(addr).await?;
    let session = zenoh::open(zenoh::Config::from_env()?).await?;
    let config_publisher = session.declare_publisher(CONFIG_KEY).await?;
    let history = Arc::new(Mutex::new(history));
    let config = Arc::new(Mutex::new(ConfigState {
        publisher: config_publisher,
        applied: BTreeMap::new(),
    }));
    let readings_app = Router::new()
        .route("/readings", get(readings))
        .with_state(Arc::clone(&history));
    let config_app = Router::new()
        .route("/config", get(configs).post(post_config))
        .with_state(Arc::clone(&config));
    let app = Router::new()
        .merge(readings_app)
        .merge(config_app)
        .fallback_service(ServeDir::new(dashboard_dir));
    eprintln!("Fleet HTTP API listening on {}", listener.local_addr()?);

    tokio::select! {
        result = ingest(&session, history) => result,
        result = ingest_applied(&session, config) => result,
        result = async { axum::serve(listener, app).await } => Ok(result?),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wire_protocol::{NodeId, RecordId};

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
        let mut history = History::default();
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

    #[test]
    fn telemetry_becomes_stale_without_new_readings_and_recovers_on_receipt() {
        let mut history = History::default();
        let start = Instant::now();
        let reading = sample(2, 2000);
        assert_eq!(history.telemetry_status(start), "waiting");
        history.record(reading, start);
        assert_eq!(
            history.telemetry_status(start + Duration::from_millis(4_999)),
            "live"
        );
        let stale_at = start + Duration::from_secs(5);
        assert_eq!(history.telemetry_status(stale_at), "stale");
        assert_eq!(history.readings.back(), Some(&reading));
        let recovery = sample(3, 2001);
        history.record(recovery, stale_at);
        assert_eq!(history.telemetry_status(stale_at), "live");
        assert_eq!(history.readings.len(), 2);
        assert_eq!(history.readings.back(), Some(&recovery));
    }

    #[test]
    fn repeated_node_and_record_pair_is_stored_once() {
        let mut history = History::default();
        let start = Instant::now();
        let reading = sample(2, 2000);
        history.record(reading, start);
        history.record(reading, start + Duration::from_secs(1));
        assert_eq!(history.readings.len(), 1);
        assert_eq!(history.readings.back(), Some(&reading));
    }

    #[test]
    fn distinct_record_ids_from_the_same_node_are_both_stored() {
        let mut history = History::default();
        let start = Instant::now();
        let first = sample(2, 2000);
        let second = sample(3, 2001);
        history.record(first, start);
        history.record(second, start + Duration::from_secs(1));
        assert_eq!(history.readings.len(), 2);
        assert_eq!(history.readings.front(), Some(&first));
        assert_eq!(history.readings.back(), Some(&second));
    }

    #[test]
    fn duplicate_does_not_make_a_stale_history_live() {
        let mut history = History::default();
        let start = Instant::now();
        let reading = sample(2, 2000);
        history.record(reading, start);
        let stale_at = start + Duration::from_secs(5);
        assert_eq!(history.telemetry_status(stale_at), "stale");
        history.record(reading, stale_at);
        assert_eq!(history.telemetry_status(stale_at), "stale");
        assert_eq!(history.readings.len(), 1);
    }

    #[test]
    fn seen_pairs_are_pruned_with_the_retained_history() {
        let mut history = History::default();
        let start = Instant::now();
        for record_byte in 1..=u8::try_from(HISTORY_LIMIT).unwrap() {
            history.record(sample(record_byte, 2000), start);
        }
        assert_eq!(history.readings.len(), HISTORY_LIMIT);
        assert_eq!(history.seen.len(), HISTORY_LIMIT);
        let oldest = sample(1, 2000);
        history.record(sample(0, 2000), start);
        assert_eq!(history.readings.len(), HISTORY_LIMIT);
        assert_eq!(history.seen.len(), HISTORY_LIMIT);
        assert!(!history.seen.contains(&(oldest.node.0, oldest.record.0)));
        assert_eq!(history.readings.front(), Some(&sample(2, 2000)));
    }

    #[test]
    fn positional_bind_address_still_parses_without_history_configuration() {
        let config = parse_config(["127.0.0.1:9090".to_string()], None).unwrap();
        assert_eq!(config.addr, "127.0.0.1:9090".parse().unwrap());
        assert_eq!(config.history_path, None);

        let default = parse_config(Vec::new(), None).unwrap();
        assert_eq!(default.addr, "127.0.0.1:8080".parse().unwrap());
        assert_eq!(default.history_path, None);
    }

    #[test]
    fn history_path_comes_from_flag_or_environment_with_flag_precedence() {
        let from_env = parse_config(Vec::new(), Some("/tmp/env-history.log".into())).unwrap();
        assert_eq!(
            from_env.history_path,
            Some(PathBuf::from("/tmp/env-history.log"))
        );

        let from_flag = parse_config(
            [
                "--history-file".to_string(),
                "/tmp/flag-history.log".to_string(),
                "127.0.0.1:0".to_string(),
            ],
            Some("/tmp/env-history.log".into()),
        )
        .unwrap();
        assert_eq!(from_flag.addr, "127.0.0.1:0".parse().unwrap());
        assert_eq!(
            from_flag.history_path,
            Some(PathBuf::from("/tmp/flag-history.log"))
        );

        let inline = parse_config(["--history-file=/tmp/inline.log".to_string()], None).unwrap();
        assert_eq!(inline.history_path, Some(PathBuf::from("/tmp/inline.log")));

        let empty_env = parse_config(Vec::new(), Some(String::new())).unwrap();
        assert_eq!(empty_env.history_path, None);
    }

    #[test]
    fn file_backed_history_appends_only_accepted_readings_and_seeds_seen_on_reload() {
        use crate::history_store::TempHistoryPath;

        let temp = TempHistoryPath::new("history");
        let start = Instant::now();
        {
            let (store, loaded) = HistoryStore::open(temp.path(), HISTORY_LIMIT).unwrap();
            assert!(loaded.is_empty());
            let mut history = History::with_store(store, loaded);
            let first = sample(2, 2000);
            history.record(first, start);
            history.record(first, start + Duration::from_secs(1));
            history.record(sample(3, 2001), start + Duration::from_secs(2));
        }

        let (store, loaded) = HistoryStore::open(temp.path(), HISTORY_LIMIT).unwrap();
        assert_eq!(loaded, vec![sample(2, 2000), sample(3, 2001)]);

        let mut reloaded = History::with_store(store, loaded);
        assert_eq!(reloaded.readings.len(), 2);
        assert!(
            reloaded
                .seen
                .contains(&(sample(2, 2000).node.0, sample(2, 2000).record.0))
        );
        assert!(
            reloaded
                .seen
                .contains(&(sample(3, 2001).node.0, sample(3, 2001).record.0))
        );

        // A duplicate of a reloaded reading is ignored and not re-appended.
        reloaded.record(sample(2, 2000), start);
        assert_eq!(reloaded.readings.len(), 2);
        assert_eq!(reloaded.telemetry_status(start), "waiting");

        let fresh = sample(4, 2002);
        reloaded.record(fresh, start);
        assert_eq!(reloaded.readings.len(), 3);
        drop(reloaded);

        let (_store, loaded) = HistoryStore::open(temp.path(), HISTORY_LIMIT).unwrap();
        assert_eq!(loaded, vec![sample(2, 2000), sample(3, 2001), fresh]);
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

    #[test]
    fn confirmed_config_tracks_latest_revision_per_node_and_ignores_stale() {
        let node = NodeId([1; 16]);
        let first = ReportingConfig {
            node,
            revision: NonZeroU32::new(2).unwrap(),
            interval_ms: NonZeroU32::new(250).unwrap(),
        };
        let stale = ReportingConfig {
            node,
            revision: NonZeroU32::new(1).unwrap(),
            interval_ms: NonZeroU32::new(5_000).unwrap(),
        };
        let other = ReportingConfig {
            node: NodeId([2; 16]),
            revision: NonZeroU32::new(1).unwrap(),
            interval_ms: NonZeroU32::new(1_000).unwrap(),
        };
        let mut applied = BTreeMap::new();
        record_applied(&mut applied, first);
        record_applied(&mut applied, stale);
        assert_eq!(applied.get(&[1; 16]), Some(&first));
        record_applied(&mut applied, other);
        assert_eq!(applied.len(), 2);
        assert_eq!(applied.get(&[2; 16]), Some(&other));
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
