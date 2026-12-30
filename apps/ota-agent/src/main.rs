//! `ota-agent` — signed OTA installation agent (nixy-edge M4-5/M4-6).
//!
//! Serves `docs/m4-signed-ota.md` §4.4: SQLite state store, CLI, package
//! verify/stage/health/activate/rollback, interrupted-update recovery, the
//! loopback-only `GET /api/status` API, the Zenoh fleet heartbeat/poll/chunk
//! client, and the `bench/device/ota` delivery queryable.

#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![allow(dead_code)] // Some store/install helpers are exercised by unit tests only.

mod delivery;
mod fleet;
mod http;
mod install;
mod store;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use install::{Agent, AgentConfig, AgentHandle, Logger};
use store::Store;

const DEFAULT_ROOT: &str = "nixy-ota";
const DEFAULT_DEVICE_ID: &str = "pi-gateway-01";
const DEFAULT_TARGET: &str = "pi-gateway";
const DEFAULT_MAX_PACKAGE_BYTES: usize = 67_108_864;
const DEFAULT_HEALTH_TIMEOUT_MS: u64 = 5_000;
const DEFAULT_HEARTBEAT_INTERVAL_MS: u64 = 1_000;
const DEFAULT_ADDR: &str = "127.0.0.1:8084";

mod env {
    pub(crate) const ROOT: &str = "NIXY_OTA_ROOT";
    pub(crate) const STATE: &str = "NIXY_OTA_STATE";
    pub(crate) const DEVICE_ID: &str = "NIXY_OTA_DEVICE_ID";
    pub(crate) const TARGET: &str = "NIXY_OTA_TARGET";
    pub(crate) const TRUSTED_KEYS: &str = "NIXY_OTA_TRUSTED_KEYS";
    pub(crate) const MAX_PACKAGE_BYTES: &str = "NIXY_OTA_MAX_PACKAGE_BYTES";
    pub(crate) const HEALTH_TIMEOUT_MS: &str = "NIXY_OTA_HEALTH_TIMEOUT_MS";
    pub(crate) const HEARTBEAT_INTERVAL_MS: &str = "NIXY_OTA_HEARTBEAT_INTERVAL_MS";
    pub(crate) const RESTART_COMMAND: &str = "NIXY_OTA_RESTART_COMMAND";
}

mod flag {
    pub(crate) const ROOT: &str = "root";
    pub(crate) const STATE: &str = "state";
    pub(crate) const DEVICE_ID: &str = "device-id";
    pub(crate) const TARGET: &str = "target";
    pub(crate) const TRUSTED_KEYS: &str = "trusted-keys";
    pub(crate) const MAX_PACKAGE_BYTES: &str = "max-package-bytes";
    pub(crate) const HEALTH_TIMEOUT_MS: &str = "health-timeout-ms";
    pub(crate) const HEARTBEAT_INTERVAL_MS: &str = "heartbeat-interval-ms";
    pub(crate) const RESTART_COMMAND: &str = "restart-command";
}

#[derive(Debug, Clone, Default)]
struct Pending {
    root: Option<String>,
    state: Option<String>,
    device_id: Option<String>,
    target: Option<String>,
    trusted_keys: Option<String>,
    max_package_bytes: Option<usize>,
    health_timeout_ms: Option<u64>,
    heartbeat_interval_ms: Option<u64>,
    restart_command: Option<String>,
    addr: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct Config {
    pub root: PathBuf,
    pub state: PathBuf,
    pub device_id: String,
    pub target: String,
    pub trusted_keys: PathBuf,
    pub max_package_bytes: usize,
    pub health_timeout_ms: u64,
    pub heartbeat_interval_ms: u64,
    pub restart_command: Option<PathBuf>,
    pub addr: std::net::SocketAddr,
}

#[derive(Debug, Clone, Default)]
struct Env {
    root: Option<String>,
    state: Option<String>,
    device_id: Option<String>,
    target: Option<String>,
    trusted_keys: Option<String>,
    max_package_bytes: Option<String>,
    health_timeout_ms: Option<String>,
    heartbeat_interval_ms: Option<String>,
    restart_command: Option<String>,
}

impl Env {
    fn from_process() -> Self {
        Self {
            root: std::env::var(env::ROOT).ok(),
            state: std::env::var(env::STATE).ok(),
            device_id: std::env::var(env::DEVICE_ID).ok(),
            target: std::env::var(env::TARGET).ok(),
            trusted_keys: std::env::var(env::TRUSTED_KEYS).ok(),
            max_package_bytes: std::env::var(env::MAX_PACKAGE_BYTES).ok(),
            health_timeout_ms: std::env::var(env::HEALTH_TIMEOUT_MS).ok(),
            heartbeat_interval_ms: std::env::var(env::HEARTBEAT_INTERVAL_MS).ok(),
            restart_command: std::env::var(env::RESTART_COMMAND).ok(),
        }
    }
}

fn parse_config(args: impl Iterator<Item = String>, env: &Env) -> Result<Config, String> {
    let mut pending = Pending::default();
    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        if let Some(rest) = arg.strip_prefix("--") {
            if let Some((name, value)) = rest.split_once('=') {
                apply_flag(&mut pending, name, value.to_string())?;
            } else {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --{rest}"))?;
                apply_flag(&mut pending, rest, value.to_string())?;
            }
            continue;
        }
        if arg.starts_with('-') {
            return Err(format!("unknown option: {arg}"));
        }
        if pending.addr.is_some() {
            return Err("unexpected positional argument after the API address".to_string());
        }
        pending.addr = Some(arg);
    }
    finish_config(pending, env)
}

fn apply_flag(pending: &mut Pending, name: &str, value: String) -> Result<(), String> {
    match name {
        flag::ROOT => {
            if value.is_empty() {
                return Err(format!("--{name} must not be empty"));
            }
            pending.root = Some(value);
        }
        flag::STATE => {
            if value.is_empty() {
                return Err(format!("--{name} must not be empty"));
            }
            pending.state = Some(value);
        }
        flag::DEVICE_ID => {
            validate_device_id(name, &value)?;
            pending.device_id = Some(value);
        }
        flag::TARGET => {
            validate_target(name, &value)?;
            pending.target = Some(value);
        }
        flag::TRUSTED_KEYS => {
            if value.is_empty() {
                return Err(format!("--{name} must not be empty"));
            }
            pending.trusted_keys = Some(value);
        }
        flag::MAX_PACKAGE_BYTES => {
            pending.max_package_bytes = Some(parse_positive_usize(name, &value)?);
        }
        flag::HEALTH_TIMEOUT_MS => {
            pending.health_timeout_ms = Some(parse_positive_u64(name, &value)?);
        }
        flag::HEARTBEAT_INTERVAL_MS => {
            pending.heartbeat_interval_ms = Some(parse_positive_u64(name, &value)?);
        }
        flag::RESTART_COMMAND => pending.restart_command = Some(value),
        other => return Err(format!("unknown option: --{other}")),
    }
    Ok(())
}

fn finish_config(pending: Pending, env: &Env) -> Result<Config, String> {
    let root = PathBuf::from(
        resolve_string(
            pending.root,
            env.root.as_deref(),
            env::ROOT,
            Some(DEFAULT_ROOT),
        )?
        .ok_or_else(|| format!("{env} is required", env = env::ROOT))?,
    );
    let state = match resolve_string(pending.state, env.state.as_deref(), env::STATE, None)? {
        Some(state) => PathBuf::from(state),
        None => root.join("ota.db"),
    };
    let device_id = resolve_string(
        pending.device_id,
        env.device_id.as_deref(),
        env::DEVICE_ID,
        Some(DEFAULT_DEVICE_ID),
    )?
    .ok_or_else(|| format!("{env} is required", env = env::DEVICE_ID))?;
    validate_device_id("device-id", &device_id)?;
    let target = resolve_string(
        pending.target,
        env.target.as_deref(),
        env::TARGET,
        Some(DEFAULT_TARGET),
    )?
    .ok_or_else(|| format!("{env} is required", env = env::TARGET))?;
    validate_target("target", &target)?;
    let trusted_keys = resolve_string(
        pending.trusted_keys,
        env.trusted_keys.as_deref(),
        env::TRUSTED_KEYS,
        None,
    )?
    .ok_or_else(|| {
        format!(
            "--{} or {} is required",
            flag::TRUSTED_KEYS,
            env::TRUSTED_KEYS
        )
    })?;
    let max_package_bytes = resolve_usize(
        pending.max_package_bytes,
        env.max_package_bytes.as_deref(),
        env::MAX_PACKAGE_BYTES,
        Some(DEFAULT_MAX_PACKAGE_BYTES),
    )?;
    let health_timeout_ms = resolve_u64(
        pending.health_timeout_ms,
        env.health_timeout_ms.as_deref(),
        env::HEALTH_TIMEOUT_MS,
        Some(DEFAULT_HEALTH_TIMEOUT_MS),
    )?;
    let heartbeat_interval_ms = resolve_u64(
        pending.heartbeat_interval_ms,
        env.heartbeat_interval_ms.as_deref(),
        env::HEARTBEAT_INTERVAL_MS,
        Some(DEFAULT_HEARTBEAT_INTERVAL_MS),
    )?;
    let restart_command = resolve_string(
        pending.restart_command,
        env.restart_command.as_deref(),
        env::RESTART_COMMAND,
        None,
    )?
    .map(PathBuf::from);
    // It runs without a shell, so a command line would only fail at the first
    // update.
    if let Some(program) = restart_command.as_ref().filter(|path| !path.is_file()) {
        return Err(format!(
            "--{} must be the path of a program: {}",
            flag::RESTART_COMMAND,
            program.display()
        ));
    }
    let addr =
        resolve_string(pending.addr, None, "", None)?.unwrap_or_else(|| DEFAULT_ADDR.to_string());
    let addr: std::net::SocketAddr = addr
        .parse()
        .map_err(|_| format!("invalid API address: {addr}"))?;
    ensure_loopback(addr)?;
    Ok(Config {
        root,
        state,
        device_id,
        target,
        trusted_keys: PathBuf::from(trusted_keys),
        max_package_bytes,
        health_timeout_ms,
        heartbeat_interval_ms,
        restart_command,
        addr,
    })
}

fn resolve_string(
    flag: Option<String>,
    env: Option<&str>,
    env_name: &str,
    default: Option<&str>,
) -> Result<Option<String>, String> {
    Ok(match flag {
        Some(value) => Some(value),
        None => match env {
            Some("") => return Err(format!("{env_name} must not be empty")),
            Some(value) => Some(value.to_string()),
            None => default.map(|default| default.to_string()),
        },
    })
}

fn resolve_usize(
    flag: Option<usize>,
    env: Option<&str>,
    env_name: &str,
    default: Option<usize>,
) -> Result<usize, String> {
    Ok(match flag {
        Some(value) => value,
        None => match env {
            Some(value) => parse_positive_usize(env_name, value)?,
            None => default.ok_or_else(|| format!("{env_name} is required"))?,
        },
    })
}

fn resolve_u64(
    flag: Option<u64>,
    env: Option<&str>,
    env_name: &str,
    default: Option<u64>,
) -> Result<u64, String> {
    Ok(match flag {
        Some(value) => value,
        None => match env {
            Some(value) => parse_positive_u64(env_name, value)?,
            None => default.ok_or_else(|| format!("{env_name} is required"))?,
        },
    })
}

fn parse_positive_usize(flag: &str, text: &str) -> Result<usize, String> {
    let value: usize = text
        .parse()
        .map_err(|_| format!("{flag} must be a positive integer, got {text:?}"))?;
    if value == 0 {
        return Err(format!("{flag} must be greater than 0, got {text:?}"));
    }
    Ok(value)
}

fn parse_positive_u64(flag: &str, text: &str) -> Result<u64, String> {
    let value: u64 = text
        .parse()
        .map_err(|_| format!("{flag} must be a positive integer, got {text:?}"))?;
    if value == 0 {
        return Err(format!("{flag} must be greater than 0, got {text:?}"));
    }
    Ok(value)
}

fn validate_device_id(source: &str, value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("{source} must not be empty"));
    }
    if value.len() > 64 {
        return Err(format!("{source} must be at most 64 characters"));
    }
    if !value.bytes().all(|byte| matches!(byte, 0x21..=0x7E)) {
        return Err(format!("{source} must contain only visible ASCII"));
    }
    Ok(())
}

fn validate_target(source: &str, value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("{source} must not be empty"));
    }
    if value.len() > 64 {
        return Err(format!("{source} must be at most 64 characters"));
    }
    if !value
        .chars()
        .all(|char| matches!(char, 'a'..='z' | '0'..='9' | '-'))
    {
        return Err(format!(
            "{source} must contain only lowercase letters, digits, and '-'"
        ));
    }
    Ok(())
}

fn ensure_loopback(addr: std::net::SocketAddr) -> Result<(), String> {
    if addr.ip().is_loopback() {
        Ok(())
    } else {
        Err(format!(
            "OTA agent HTTP API must listen on a loopback address, got {addr}"
        ))
    }
}

fn read_trust_store(path: &Path) -> Result<ota::TrustStore, String> {
    let metadata = fs::metadata(path)
        .map_err(|error| format!("failed to read trusted keys {}: {error}", path.display()))?;
    if !metadata.is_file() {
        return Err(format!(
            "trusted keys path {} is not a file",
            path.display()
        ));
    }
    let bytes = fs::read(path)
        .map_err(|error| format!("failed to read trusted keys {}: {error}", path.display()))?;
    if bytes.is_empty() {
        return Err(format!("trusted keys file {} is empty", path.display()));
    }
    ota::TrustStore::from_json_bytes(&bytes)
        .map_err(|error| format!("invalid trusted keys {}: {error}", path.display()))
}

fn now_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

#[tokio::main(worker_threads = 1)]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let config = parse_config(std::env::args().skip(1), &Env::from_process())?;
    let log: Logger = Arc::new(|line| eprintln!("{line}"));
    let trust_store = read_trust_store(&config.trusted_keys)?;

    install::prepare_directories(&config.root)?;
    let now = now_unix_ms();
    let mut store = Store::open(&config.state, &config.device_id, now)?;
    let agent_config = AgentConfig {
        root: config.root.clone(),
        device_id: config.device_id.clone(),
        target: config.target.clone(),
        max_package_bytes: config.max_package_bytes,
        health_timeout_ms: config.health_timeout_ms,
        restart_command: config.restart_command.clone(),
    };
    install::recover(&agent_config, &mut store, &log, now)?;
    let state = store.state()?;
    log(&format!(
        "OTA agent device={} target={} root={} state={} active_version={}",
        config.device_id,
        config.target,
        config.root.display(),
        state.state.as_str(),
        state
            .active
            .as_ref()
            .map(|release| release.version.to_string())
            .unwrap_or_else(|| "none".to_string()),
    ));

    let http_store = Store::open(&config.state, &config.device_id, now)?;
    let read_store = Arc::new(Mutex::new(Store::open(
        &config.state,
        &config.device_id,
        now,
    )?));
    let agent = Agent::new(agent_config.clone(), store, trust_store, Arc::clone(&log));
    let agent = Arc::new(AgentHandle::new(agent));

    let status_state = Arc::new(http::StatusState::new(http_store, &config.target));
    let app = http::router(Arc::clone(&status_state));

    let session = zenoh::open(zenoh::Config::from_env()?).await?;
    // Declare the delivery queryable before serving HTTP or polling so phone
    // delivery works regardless of fleet-server reachability (§4.3.2).
    let queryable = session.declare_queryable(delivery::DEVICE_KEY).await?;
    let delivery_state = Arc::new(Mutex::new(delivery::DeliveryState::new(
        config.root.join("incoming"),
        agent_config.clone(),
        Arc::clone(&agent),
        Arc::clone(&read_store),
        Arc::clone(&log),
    )));
    let delivery_log = Arc::clone(&log);
    tokio::spawn(async move {
        if let Err(error) = delivery::serve(queryable, delivery_state, delivery_log).await {
            eprintln!("OTA delivery queryable failed: {error}");
        }
    });

    let mut poller = fleet::FleetPoller::new(agent, read_store, agent_config, Arc::clone(&log));
    let transport = fleet::ZenohTransport::new(session);
    let heartbeat_interval = std::time::Duration::from_millis(config.heartbeat_interval_ms);
    tokio::spawn(async move {
        poller.run(&transport, heartbeat_interval).await;
    });

    let listener = tokio::net::TcpListener::bind(config.addr).await?;
    let local = listener.local_addr()?;
    log(&format!("OTA agent HTTP API listening on {local}"));
    axum::serve(listener, app).await?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    fn parse(args: &[&str], env: &[(&str, &str)]) -> Result<Config, String> {
        let mut env_store = Env::default();
        for (name, value) in env {
            match *name {
                env::ROOT => env_store.root = Some(value.to_string()),
                env::STATE => env_store.state = Some(value.to_string()),
                env::DEVICE_ID => env_store.device_id = Some(value.to_string()),
                env::TARGET => env_store.target = Some(value.to_string()),
                env::TRUSTED_KEYS => env_store.trusted_keys = Some(value.to_string()),
                env::MAX_PACKAGE_BYTES => env_store.max_package_bytes = Some(value.to_string()),
                env::HEALTH_TIMEOUT_MS => env_store.health_timeout_ms = Some(value.to_string()),
                env::HEARTBEAT_INTERVAL_MS => {
                    env_store.heartbeat_interval_ms = Some(value.to_string())
                }
                _ => {}
            }
        }
        parse_config(args.iter().map(|arg| (*arg).to_string()), &env_store)
    }

    #[test]
    fn defaults_with_required_trusted_keys() {
        let config = parse(&[], &[(env::TRUSTED_KEYS, trusted_keys_path_str())]).unwrap();
        assert_eq!(config.root, PathBuf::from(DEFAULT_ROOT));
        assert_eq!(config.state, PathBuf::from(DEFAULT_ROOT).join("ota.db"));
        assert_eq!(config.device_id, DEFAULT_DEVICE_ID);
        assert_eq!(config.target, DEFAULT_TARGET);
        assert_eq!(config.max_package_bytes, DEFAULT_MAX_PACKAGE_BYTES);
        assert_eq!(config.health_timeout_ms, DEFAULT_HEALTH_TIMEOUT_MS);
        assert_eq!(config.heartbeat_interval_ms, DEFAULT_HEARTBEAT_INTERVAL_MS);
        assert_eq!(config.addr.to_string(), DEFAULT_ADDR);
    }

    fn trusted_keys_path_str() -> &'static str {
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../bench/fixtures/ota/test-trusted-keys.json"
        )
    }

    #[test]
    fn flag_overrides_env() {
        let config = parse(
            &["--root", "/custom/root", "--device-id", "dev-02"],
            &[
                (env::ROOT, "/env/root"),
                (env::DEVICE_ID, "env-device"),
                (env::TRUSTED_KEYS, trusted_keys_path_str()),
            ],
        )
        .unwrap();
        assert_eq!(config.root, PathBuf::from("/custom/root"));
        assert_eq!(config.device_id, "dev-02");
        assert_eq!(config.target, DEFAULT_TARGET);
        assert_eq!(config.state, PathBuf::from("/custom/root").join("ota.db"));
    }

    #[test]
    fn inline_flag_equals_form_is_accepted() {
        let config = parse(
            &["--target=arm-gateway", "--health-timeout-ms=250"],
            &[(env::TRUSTED_KEYS, trusted_keys_path_str())],
        )
        .unwrap();
        assert_eq!(config.target, "arm-gateway");
        assert_eq!(config.health_timeout_ms, 250);
    }

    #[test]
    fn state_defaults_to_root_ota_db() {
        let config = parse(
            &["--root", "/tmp/root", "--state", "/tmp/custom.db"],
            &[(env::TRUSTED_KEYS, trusted_keys_path_str())],
        )
        .unwrap();
        assert_eq!(config.state, PathBuf::from("/tmp/custom.db"));
    }

    #[test]
    fn missing_trusted_keys_is_an_error() {
        let error = parse(&[], &[]).unwrap_err();
        assert!(error.contains(env::TRUSTED_KEYS));
        assert!(error.contains(flag::TRUSTED_KEYS));
    }

    #[test]
    fn empty_trusted_keys_is_an_error() {
        for (name, _value) in [(flag::TRUSTED_KEYS, ""), (env::TRUSTED_KEYS, "")] {
            let mut args: Vec<&str> = vec![];
            let mut env_pairs: Vec<(&str, &str)> = vec![];
            if name == flag::TRUSTED_KEYS {
                args.push("--trusted-keys");
                args.push("");
            } else {
                env_pairs.push((env::TRUSTED_KEYS, ""));
            }
            let error = parse(&args, &env_pairs).unwrap_err();
            assert!(error.contains("must not be empty"), "{error}");
        }
    }

    #[test]
    fn unknown_flag_and_missing_value_are_errors() {
        assert!(
            parse(
                &["--bogus", "x"],
                &[(env::TRUSTED_KEYS, trusted_keys_path_str())]
            )
            .unwrap_err()
            .contains("unknown option")
        );
        assert!(
            parse(&["--root"], &[(env::TRUSTED_KEYS, trusted_keys_path_str())])
                .unwrap_err()
                .contains("missing value")
        );
        assert!(
            parse(
                &["--root=", ""],
                &[(env::TRUSTED_KEYS, trusted_keys_path_str())]
            )
            .unwrap_err()
            .contains("must not be empty")
        );
    }

    #[test]
    fn extra_positional_argument_is_an_error() {
        let error = parse(
            &["127.0.0.1:8084", "extra"],
            &[(env::TRUSTED_KEYS, trusted_keys_path_str())],
        )
        .unwrap_err();
        assert!(error.contains("unexpected positional"));
    }

    #[test]
    fn numeric_bounds_are_enforced() {
        for (args, env) in [
            (["--max-package-bytes", "0"], []),
            (["--health-timeout-ms", "0"], []),
            (["--heartbeat-interval-ms", "0"], []),
            (["--max-package-bytes", "-1"], []),
            (["--max-package-bytes", "99999999999999999999999"], []),
        ] {
            let error = parse(&args, &env).unwrap_err();
            assert!(
                error.contains("must be a positive integer")
                    || error.contains("must be greater than 0"),
                "{error}"
            );
        }
    }

    #[test]
    fn non_loopback_address_is_rejected() {
        for addr in ["0.0.0.0:8084", "192.168.1.5:8084", "255.255.255.255:8084"] {
            let error =
                parse(&[addr], &[(env::TRUSTED_KEYS, trusted_keys_path_str())]).unwrap_err();
            assert!(error.contains("loopback"), "{error}");
        }
    }

    #[test]
    fn loopback_addresses_are_accepted() {
        for addr in ["127.0.0.1:8084", "127.0.0.1:0", "[::1]:8084"] {
            let config = parse(&[addr], &[(env::TRUSTED_KEYS, trusted_keys_path_str())]).unwrap();
            assert_eq!(config.addr.to_string(), addr);
        }
    }

    #[test]
    fn invalid_device_id_and_target_are_rejected() {
        let error = parse(
            &["--device-id", "Bad ID", "--target", "Bad_Target"],
            &[(env::TRUSTED_KEYS, trusted_keys_path_str())],
        )
        .unwrap_err();
        assert!(
            error.contains("device-id") || error.contains("target"),
            "{error}"
        );
    }

    #[test]
    fn read_trust_store_errors() {
        let missing = read_trust_store(Path::new("/no/such/trusted-keys.json"));
        assert!(missing.is_err());
        let empty = tempfile::tempdir().unwrap();
        let empty_path = empty.path().join("empty.json");
        fs::write(&empty_path, "").unwrap();
        assert!(read_trust_store(&empty_path).is_err());
        let invalid = tempfile::tempdir().unwrap();
        let invalid_path = invalid.path().join("invalid.json");
        fs::write(&invalid_path, "{not json").unwrap();
        assert!(read_trust_store(&invalid_path).is_err());
        let valid = read_trust_store(Path::new(trusted_keys_path_str()));
        assert!(valid.is_ok());
        let too_many = tempfile::tempdir().unwrap();
        let too_many_path = too_many.path().join("too-many.json");
        fs::write(
            &too_many_path,
            r#"[{"key_id":1,"public_key":"00"},{"key_id":2,"public_key":"00"},{"key_id":3,"public_key":"00"},{"key_id":4,"public_key":"00"},{"key_id":5,"public_key":"00"}]"#,
        )
        .unwrap();
        assert!(read_trust_store(&too_many_path).is_err());
    }
}
