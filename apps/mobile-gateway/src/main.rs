//! `mobile-gateway` binary (M3-5).
//!
//! Ingests node telemetry from Zenoh into the local durable store and spools
//! it to the fleet server with ack-after-commit and exponential retry. The
//! HTTP API itself is served in M3-6; this milestone parses the CLI,
//! validates the configured loopback address, and prints the bind line.

mod uplink;

#[allow(dead_code)] // M3-5 wires telemetry ingest/upload; the config-request and
// config-state store API is consumed by the HTTP API (M3-6) and config queue (M3-7).
mod store;

use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use store::{CommitOutcome, Logger, Store, StoreCaps, StoreError};
use tokio::time::sleep_until;
use uplink::{Delivery, Gateway, ZenohUplink};
use wire_protocol::{MAX_ACK_RECORDS, Message, decode};

/// Zenoh key nodes publish v1 `Telemetry` frames on.
const NODE_TELEMETRY_KEY: &str = "bench/nodes/telemetry";

/// Default durable store path.
const DEFAULT_STORE_PATH: &str = "nixy-mobile.db";
/// Default HTTP bind address (loopback only).
const DEFAULT_ADDR: &str = "127.0.0.1:8083";
/// Default static file directory, consumed by the HTTP server in M3-6.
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
}

/// Command-line flags accepted by [`parse_config`].
mod flag {
    pub const STORE: &str = "--store";
    pub const STORE_MAX_ROWS: &str = "--store-max-rows";
    pub const STORE_MAX_BYTES: &str = "--store-max-bytes";
    pub const HISTORY_MAX_ROWS: &str = "--history-max-rows";
    pub const HISTORY_MAX_BYTES: &str = "--history-max-bytes";
    pub const BATCH_MAX: &str = "--batch-max";
    pub const UI_DIR: &str = "--ui-dir";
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
    /// Static file directory, read by the HTTP server in M3-6.
    #[allow(dead_code)] // Consumed by the HTTP static file server in M3-6.
    pub ui_dir: PathBuf,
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
        }
    }
}

fn parse_config(args: impl IntoIterator<Item = String>, env: &Env) -> Result<Config, String> {
    let mut store_path: Option<String> = None;
    let mut store_max_rows: Option<usize> = None;
    let mut store_max_bytes: Option<usize> = None;
    let mut history_max_rows: Option<usize> = None;
    let mut history_max_bytes: Option<usize> = None;
    let mut batch_max: Option<usize> = None;
    let mut ui_dir: Option<String> = None;
    let mut positional: Option<String> = None;

    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        if let Some((flag, value)) = arg.split_once('=') {
            match flag {
                flag::STORE => store_path = Some(require_non_empty(flag, value)?),
                flag::STORE_MAX_ROWS => store_max_rows = Some(parse_positive(flag, value)?),
                flag::STORE_MAX_BYTES => store_max_bytes = Some(parse_positive(flag, value)?),
                flag::HISTORY_MAX_ROWS => history_max_rows = Some(parse_positive(flag, value)?),
                flag::HISTORY_MAX_BYTES => history_max_bytes = Some(parse_positive(flag, value)?),
                flag::BATCH_MAX => batch_max = Some(parse_batch_max(flag, value)?),
                flag::UI_DIR => ui_dir = Some(require_non_empty(flag, value)?),
                _ => return Err(format!("unknown mobile-gateway option: {arg}")),
            }
            continue;
        }
        match arg.as_str() {
            flag::STORE => {
                store_path = Some(require_next_non_empty(&mut args, flag::STORE)?);
            }
            flag::STORE_MAX_ROWS => {
                store_max_rows = Some(require_next_positive(&mut args, flag::STORE_MAX_ROWS)?);
            }
            flag::STORE_MAX_BYTES => {
                store_max_bytes = Some(require_next_positive(&mut args, flag::STORE_MAX_BYTES)?);
            }
            flag::HISTORY_MAX_ROWS => {
                history_max_rows = Some(require_next_positive(&mut args, flag::HISTORY_MAX_ROWS)?);
            }
            flag::HISTORY_MAX_BYTES => {
                history_max_bytes =
                    Some(require_next_positive(&mut args, flag::HISTORY_MAX_BYTES)?);
            }
            flag::BATCH_MAX => {
                batch_max = Some(require_next_batch_max(&mut args, flag::BATCH_MAX)?);
            }
            flag::UI_DIR => {
                ui_dir = Some(require_next_non_empty(&mut args, flag::UI_DIR)?);
            }
            arg => {
                if positional.is_some() {
                    return Err(format!("unexpected mobile-gateway argument: {arg}"));
                }
                if arg.starts_with('-') {
                    return Err(format!("unknown mobile-gateway option: {arg}"));
                }
                positional = Some(arg.to_string());
            }
        }
    }

    let store_path: &str = store_path
        .as_deref()
        .or(env.store_path.as_deref().filter(|value| !value.is_empty()))
        .unwrap_or(DEFAULT_STORE_PATH);
    let store_path = PathBuf::from(store_path);
    let store_max_rows = resolve_cap(
        store_max_rows,
        env.store_max_rows.as_deref(),
        store::DEFAULT_STORE_MAX_ROWS,
        env::STORE_MAX_ROWS,
    )?;
    let store_max_bytes = resolve_cap(
        store_max_bytes,
        env.store_max_bytes.as_deref(),
        store::DEFAULT_STORE_MAX_BYTES,
        env::STORE_MAX_BYTES,
    )?;
    let history_max_rows = resolve_cap(
        history_max_rows,
        env.history_max_rows.as_deref(),
        store::DEFAULT_HISTORY_MAX_ROWS,
        env::HISTORY_MAX_ROWS,
    )?;
    let history_max_bytes = resolve_cap(
        history_max_bytes,
        env.history_max_bytes.as_deref(),
        store::DEFAULT_HISTORY_MAX_BYTES,
        env::HISTORY_MAX_BYTES,
    )?;
    let batch_max = resolve_batch_max(batch_max, env.batch_max.as_deref(), env::BATCH_MAX)?;
    let ui_dir: &str = ui_dir
        .as_deref()
        .or(env.ui_dir.as_deref().filter(|value| !value.is_empty()))
        .unwrap_or(DEFAULT_UI_DIR);
    let addr_string = positional.unwrap_or_else(|| DEFAULT_ADDR.to_string());
    let addr = addr_string
        .parse::<std::net::SocketAddr>()
        .map_err(|_| format!("invalid mobile-gateway listen address: {addr_string}"))?;
    if !addr.ip().is_loopback() {
        return Err(format!(
            "the mobile gateway HTTP API must bind to a loopback address, got {addr}"
        ));
    }

    Ok(Config {
        store_path,
        store_max_rows,
        store_max_bytes,
        history_max_rows,
        history_max_bytes,
        batch_max,
        ui_dir: PathBuf::from(ui_dir),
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

fn require_next_non_empty<I>(args: &mut I, flag: &str) -> Result<String, String>
where
    I: Iterator<Item = String>,
{
    let value = args
        .next()
        .ok_or_else(|| format!("{flag} expects a value"))?;
    require_non_empty(flag, &value)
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

fn require_next_positive<I>(args: &mut I, flag: &str) -> Result<usize, String>
where
    I: Iterator<Item = String>,
{
    let value = args
        .next()
        .ok_or_else(|| format!("{flag} expects a value"))?;
    parse_positive(flag, &value)
}

fn require_next_batch_max<I>(args: &mut I, flag: &str) -> Result<usize, String>
where
    I: Iterator<Item = String>,
{
    let value = args
        .next()
        .ok_or_else(|| format!("{flag} expects a value"))?;
    parse_batch_max(flag, &value)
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
    store: &Store,
    batch_max: usize,
    addr: std::net::SocketAddr,
) -> Result<Vec<String>, StoreError> {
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
fn hex(id: &[u8; 16]) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(32);
    for byte in id {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Decodes one Zenoh sample and commits it to the store, logging the outcome.
async fn commit_frame(store: &mut Store, log: &Logger, frame: &[u8]) -> Result<(), StoreError> {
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
                CommitOutcome::Stored { .. } => log(&format!(
                    "Spooled node={} record={}",
                    hex(&reading.node.0),
                    hex(&reading.record.0)
                )),
                CommitOutcome::Duplicate => log(&format!(
                    "Duplicate node={} record={} ignored",
                    hex(&reading.node.0),
                    hex(&reading.record.0)
                )),
                // The store logs rejected oversize payloads itself.
                CommitOutcome::Rejected { .. } => {}
            }
        }
        Ok(_) => log(&format!(
            "Ignoring non-telemetry message on {NODE_TELEMETRY_KEY}"
        )),
        Err(error) => log(&format!(
            "Ignoring invalid telemetry on {NODE_TELEMETRY_KEY}: {error}"
        )),
    }
    Ok(())
}

/// Runs the gateway until the process exits: drains the upload queue,
/// then alternates between telemetry ingest and scheduled retry attempts.
async fn run(
    session: zenoh::Session,
    mut gateway: Gateway,
    addr: std::net::SocketAddr,
    log: Logger,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let nodes = session.declare_subscriber(NODE_TELEMETRY_KEY).await?;
    let uplink = ZenohUplink::new(&session);

    for line in startup_lines(gateway.store(), gateway.batch_max(), addr).await? {
        log(&line);
    }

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
                commit_frame(gateway.store_mut(), &log, &sample.payload().to_bytes()).await?;
            }
            () = wait_until(retry_at) => {}
        }
    }
}

async fn wait_until(deadline: Option<Instant>) {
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
    let session = zenoh::open(zenoh::Config::from_env()?).await?;
    run(
        session,
        Gateway::new(store, log.clone(), config.batch_max),
        config.addr,
        log,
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

        let lines = startup_lines(&store, 4, "127.0.0.1:8083".parse().unwrap())
            .await
            .expect("lines");
        assert_eq!(
            lines[0],
            format!(
                "Mobile gateway relaying node telemetry through store {} (pending=1, history=1, batch_max=4)",
                store.path().display()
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
        let lines = startup_lines(&store, 1, "[::1]:9000".parse().unwrap())
            .await
            .expect("lines");
        assert_eq!(
            lines[0],
            format!(
                "Mobile gateway relaying node telemetry through store {} (pending=0, history=0, batch_max=1)",
                store.path().display()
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

        commit_frame(&mut store, &log, &frame)
            .await
            .expect("first commit");
        assert_eq!(store.pending_count().await.expect("pending"), 1);

        commit_frame(&mut store, &log, &frame)
            .await
            .expect("duplicate commit");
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
}
