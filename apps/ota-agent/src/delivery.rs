//! `bench/device/ota` queryable: phone-assisted delivery (M4-6, §4.3.2).
//!
//! `begin` checks the offered metadata against device state and reserves
//! `incoming/<sha256>.part`; `chunk` appends base64 chunks with offset and
//! size checks; `commit` verifies and installs the assembled package through
//! the M4-5 state machine, replying only after the state DB commit. Requests
//! naming a different `device_id` are ignored (no reply), so only the target
//! agent answers. Installs share the [`AgentHandle`] mutex with the fleet
//! poller; a concurrent attempt gets `busy` (or `have` when the package is
//! already active).

use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde::Serialize;
use serde_json::Value;

use crate::fleet::is_lower_hex_64;
use crate::install::{
    AgentConfig, AgentHandle, InstallOutcomeKind, Logger, OfferDecision, OfferMeta,
    check_offer_state, sha256_hex,
};
use crate::store::{StateRow, Store};
use ota::PackageKind;

/// Zenoh key the device agent declares its delivery queryable on.
pub(crate) const DEVICE_KEY: &str = "bench/device/ota";
/// JSON schema version of every delivery message.
pub(crate) const SCHEMA: u32 = 1;
/// Largest legal chunk payload (`1..=65536` bytes, §4.3).
pub(crate) const MAX_CHUNK_BYTES: usize = 65_536;

/// A session without a `begin` or an accepted chunk for this long is abandoned,
/// for example by a phone that walked out of range, and gives way to another
/// package. Longer than a phone's longest retry delay plus its query timeouts.
pub(crate) const SESSION_IDLE_TIMEOUT_MS: i64 = 30_000;

/// One in-progress phone delivery session.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Incoming {
    sha256: String,
    version: u32,
    size: u64,
    bytes_received: u64,
    last_activity_ms: i64,
}

impl Incoming {
    /// A clock that jumped backwards counts as idle too: refusing every other
    /// package until it catches up would be worse than one restarted delivery.
    fn is_abandoned(&self, now_ms: i64) -> bool {
        !(0..SESSION_IDLE_TIMEOUT_MS).contains(&now_ms.saturating_sub(self.last_activity_ms))
    }
}

/// Shared state of the `bench/device/ota` queryable.
pub(crate) struct DeliveryState {
    incoming_dir: PathBuf,
    config: AgentConfig,
    agent: Arc<AgentHandle>,
    read_store: Arc<Mutex<Store>>,
    log: Logger,
    session: Option<Incoming>,
}

impl DeliveryState {
    pub(crate) fn new(
        incoming_dir: PathBuf,
        config: AgentConfig,
        agent: Arc<AgentHandle>,
        read_store: Arc<Mutex<Store>>,
        log: Logger,
    ) -> Self {
        Self {
            incoming_dir,
            config,
            agent,
            read_store,
            log,
            session: None,
        }
    }

    fn log_begin(&self, req: &BeginRequest, outcome: &str, reason: &str) {
        (self.log)(&format!(
            "OTA delivery begin device={} version={} sha256={} outcome={outcome} reason={reason}",
            self.config.device_id, req.version, req.sha256
        ));
    }

    fn clear_session_for(&mut self, sha256: &str) {
        if self
            .session
            .as_ref()
            .is_some_and(|session| session.sha256 == sha256)
        {
            self.session = None;
            let _ = fs::remove_file(self.incoming_dir.join(format!("{sha256}.part")));
        }
    }

    fn start_session(&mut self, req: &BeginRequest, now_ms: i64) -> Result<(), String> {
        fs::create_dir_all(&self.incoming_dir).map_err(|error| error.to_string())?;
        OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(self.incoming_dir.join(format!("{}.part", req.sha256)))
            .map_err(|error| error.to_string())?;
        self.session = Some(Incoming {
            sha256: req.sha256.clone(),
            version: req.version,
            size: req.size,
            bytes_received: 0,
            last_activity_ms: now_ms,
        });
        Ok(())
    }

    fn handle_begin(&mut self, value: &Value, now_ms: i64) -> Vec<u8> {
        let req = match parse_begin(value) {
            Ok(req) => req,
            Err(detail) => return device_reply("rejected", "invalid", &detail, 0, None),
        };
        let offer = OfferMeta {
            kind: req.kind,
            target: &req.target,
            version: req.version,
            sha256: &req.sha256,
            size: req.size,
        };
        let state_row = match self.read_state() {
            Ok(row) => row,
            Err(error) => {
                return device_reply(
                    "rejected",
                    "state_error",
                    &error.to_string(),
                    req.version,
                    None,
                );
            }
        };
        let decision = check_offer_state(&self.config, &state_row, &offer);
        let agent = Arc::clone(&self.agent);
        match decision {
            OfferDecision::Have => {
                match agent.try_lock() {
                    Some(mut guard) => {
                        guard.mark_already_installed(req.version, &req.sha256, now_ms);
                    }
                    None => (self.log)(&format!(
                        "OTA already installed version={} sha256={}",
                        req.version, req.sha256
                    )),
                }
                self.clear_session_for(&req.sha256);
                self.log_begin(&req, "have", "");
                device_reply("have", "", "", req.version, Some(&state_row))
            }
            OfferDecision::Rejected(reason) => {
                let Some(guard) = agent.try_lock() else {
                    self.log_begin(&req, "rejected", "busy");
                    return device_reply(
                        "rejected",
                        "busy",
                        "another update is in progress",
                        req.version,
                        Some(&state_row),
                    );
                };
                guard.decline_offer(req.version, &req.sha256, reason);
                self.log_begin(&req, "rejected", reason);
                device_reply("rejected", reason, "", req.version, Some(&state_row))
            }
            OfferDecision::Ready => self.begin_ready(req, &state_row, &agent, now_ms),
        }
    }

    fn begin_ready(
        &mut self,
        req: BeginRequest,
        state_row: &StateRow,
        agent: &Arc<AgentHandle>,
        now_ms: i64,
    ) -> Vec<u8> {
        if agent.try_lock().is_none() {
            self.log_begin(&req, "rejected", "busy");
            return device_reply(
                "rejected",
                "busy",
                "another update is in progress",
                req.version,
                Some(state_row),
            );
        }
        if let Some(session) = &self.session
            && session.sha256 != req.sha256
            && session.is_abandoned(now_ms)
        {
            let sha256 = session.sha256.clone();
            (self.log)(&format!(
                "OTA delivery abandoned device={} version={} sha256={sha256}",
                self.config.device_id, session.version
            ));
            self.clear_session_for(&sha256);
        }
        if let Some(session) = &self.session
            && session.sha256 != req.sha256
        {
            self.log_begin(&req, "rejected", "busy");
            return device_reply(
                "rejected",
                "busy",
                "another delivery is in progress",
                req.version,
                Some(state_row),
            );
        }
        match self.start_session(&req, now_ms) {
            Ok(()) => {
                self.log_begin(&req, "ready", "");
                device_reply("ready", "", "", req.version, Some(state_row))
            }
            Err(detail) => {
                self.log_begin(&req, "rejected", "io_error");
                device_reply(
                    "rejected",
                    "io_error",
                    &detail,
                    req.version,
                    Some(state_row),
                )
            }
        }
    }

    fn handle_chunk(&mut self, value: &Value, now_ms: i64) -> Vec<u8> {
        let req = match parse_chunk(value) {
            Ok(req) => req,
            Err(detail) => return rejected_reply("invalid", &detail),
        };
        let Some(session) = self.session.as_mut() else {
            return rejected_reply("no_begin", "no delivery has begun");
        };
        if session.sha256 != req.sha256 {
            return rejected_reply("no_begin", "no delivery begun for this sha256");
        }
        let data = match BASE64_STANDARD.decode(&req.data) {
            Ok(data) => data,
            Err(error) => return rejected_reply("invalid", &format!("invalid base64: {error}")),
        };
        if data.is_empty() || data.len() > MAX_CHUNK_BYTES {
            return rejected_reply(
                "chunk_too_large",
                &format!("chunk length {} outside 1..={MAX_CHUNK_BYTES}", data.len()),
            );
        }
        if req.offset != session.bytes_received {
            return rejected_reply(
                "chunk_offset",
                &format!(
                    "expected offset {}, got {}",
                    session.bytes_received, req.offset
                ),
            );
        }
        let Some(end) = req
            .offset
            .checked_add(u64::try_from(data.len()).unwrap_or(u64::MAX))
        else {
            return rejected_reply("chunk_too_large", "chunk offset overflow");
        };
        if end > session.size {
            return rejected_reply(
                "chunk_too_large",
                &format!("chunk ends at {end}, declared size {}", session.size),
            );
        }
        let path = self.incoming_dir.join(format!("{}.part", session.sha256));
        let written = (|| -> std::io::Result<()> {
            let mut file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(false)
                .open(&path)?;
            file.seek(SeekFrom::Start(req.offset))?;
            file.write_all(&data)?;
            Ok(())
        })();
        if let Err(error) = written {
            return rejected_reply("io_error", &error.to_string());
        }
        session.bytes_received = end;
        session.last_activity_ms = now_ms;
        to_bytes(&ChunkOkReply {
            schema: SCHEMA,
            outcome: "chunk_ok",
            received: end,
        })
    }

    fn read_state(&self) -> Result<StateRow, crate::store::StoreError> {
        let store = self
            .read_store
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        store.state()
    }
}

/// Handles one `bench/device/ota` query payload. Returns `None` when the
/// request names another device (ignored, no reply).
pub(crate) async fn process_query(
    state: &Arc<Mutex<DeliveryState>>,
    payload: &[u8],
) -> Option<Vec<u8>> {
    let value: Value = match serde_json::from_slice(payload) {
        Ok(value) => value,
        Err(error) => {
            return Some(rejected_reply("invalid", &format!("invalid json: {error}")));
        }
    };
    match value.get("device_id") {
        None => {}
        Some(Value::String(id)) => {
            let guard = state.lock().unwrap_or_else(PoisonError::into_inner);
            if *id != guard.config.device_id {
                return None;
            }
        }
        Some(_) => return Some(rejected_reply("invalid", "device_id must be a string")),
    }
    if value.get("schema").and_then(Value::as_u64) != Some(u64::from(SCHEMA)) {
        return Some(rejected_reply("invalid", "unsupported or missing schema"));
    }
    let op = value.get("op").and_then(Value::as_str).unwrap_or("");
    let now_ms = crate::now_unix_ms();
    let reply = match op {
        "begin" => {
            let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
            guard.handle_begin(&value, now_ms)
        }
        "chunk" => {
            let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
            guard.handle_chunk(&value, now_ms)
        }
        "commit" => handle_commit(state, &value, now_ms).await,
        other => rejected_reply("invalid", &format!("unknown op {other:?}")),
    };
    Some(reply)
}

/// Serves `bench/device/ota` queries until the queryable channel closes.
pub(crate) async fn serve(
    queryable: zenoh::query::Queryable<zenoh::handlers::FifoChannelHandler<zenoh::query::Query>>,
    state: Arc<Mutex<DeliveryState>>,
    log: Logger,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    loop {
        let query = queryable.recv_async().await?;
        let payload: Vec<u8> = query
            .payload()
            .map(|bytes| bytes.to_bytes().into_owned())
            .unwrap_or_default();
        if let Some(reply) = process_query(&state, &payload).await
            && let Err(error) = query.reply(DEVICE_KEY, reply).await
        {
            log(&format!("Failed to send OTA delivery reply: {error}"));
        }
    }
}

async fn handle_commit(state: &Arc<Mutex<DeliveryState>>, value: &Value, now_ms: i64) -> Vec<u8> {
    let sha256 = match parse_commit(value) {
        Ok(sha256) => sha256,
        Err(detail) => return device_reply("rejected", "invalid", &detail, 0, None),
    };
    let prepared = match prepare_commit(state, &sha256) {
        Ok(prepared) => prepared,
        Err(reply) => return reply,
    };
    if sha256_hex(&prepared.bytes) != sha256 {
        clear_session(state, &sha256);
        return commit_rejected(
            state,
            &prepared,
            "hash_mismatch",
            "assembled package hash does not match sha256",
        );
    }
    let install_agent = Arc::clone(&prepared.agent);
    let bytes = prepared.bytes.clone();
    let joined = tokio::task::spawn_blocking(move || {
        install_agent
            .try_lock()
            .map(|mut guard| guard.install_package_bytes(&bytes, now_ms))
    })
    .await;
    let outcome = match joined {
        Ok(Some(outcome)) => outcome,
        Ok(None) => {
            return commit_rejected(state, &prepared, "busy", "another update is in progress");
        }
        Err(_) => {
            return commit_rejected(state, &prepared, "install_failed", "install task failed");
        }
    };
    clear_session(state, &sha256);
    let (outcome_str, reason, detail) = match outcome.outcome {
        InstallOutcomeKind::Installed => (
            "installed",
            String::new(),
            "health check passed".to_string(),
        ),
        InstallOutcomeKind::AlreadyInstalled => {
            ("installed", String::new(), "already_installed".to_string())
        }
        InstallOutcomeKind::RolledBack => (
            "rolled_back",
            outcome.reason.clone(),
            outcome.detail.clone(),
        ),
        InstallOutcomeKind::Rejected => {
            ("rejected", outcome.reason.clone(), outcome.detail.clone())
        }
    };
    let version = if outcome.version == 0 {
        prepared.session.version
    } else {
        outcome.version
    };
    log_commit(
        &prepared.log,
        &prepared.device_id,
        version,
        &sha256,
        outcome_str,
        &reason,
    );
    commit_reply(
        outcome_str,
        &reason,
        &detail,
        version,
        outcome.active_version.unwrap_or(0),
        outcome.active_sha256,
    )
}

fn commit_rejected(
    state: &Arc<Mutex<DeliveryState>>,
    prepared: &PreparedCommit,
    reason: &str,
    detail: &str,
) -> Vec<u8> {
    log_commit(
        &prepared.log,
        &prepared.device_id,
        prepared.session.version,
        &prepared.session.sha256,
        "rejected",
        reason,
    );
    let active = active_snapshot(state);
    commit_reply(
        "rejected",
        reason,
        detail,
        prepared.session.version,
        active.0,
        active.1,
    )
}

struct PreparedCommit {
    session: Incoming,
    bytes: Vec<u8>,
    agent: Arc<AgentHandle>,
    device_id: String,
    log: Logger,
}

fn prepare_commit(
    state: &Arc<Mutex<DeliveryState>>,
    sha256: &str,
) -> Result<PreparedCommit, Vec<u8>> {
    let guard = state.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(session) = guard.session.clone() else {
        return Err(device_reply(
            "rejected",
            "no_begin",
            "no delivery has begun",
            0,
            None,
        ));
    };
    if session.sha256 != sha256 {
        return Err(device_reply(
            "rejected",
            "no_begin",
            "no delivery begun for this sha256",
            session.version,
            None,
        ));
    }
    let path = guard.incoming_dir.join(format!("{}.part", session.sha256));
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) => {
            return Err(device_reply(
                "rejected",
                "no_begin",
                &format!("cannot read incoming file: {error}"),
                session.version,
                None,
            ));
        }
    };
    if session.bytes_received != session.size
        || u64::try_from(bytes.len()).ok() != Some(session.size)
    {
        return Err(device_reply(
            "rejected",
            "incomplete",
            &format!("received {} of {} bytes", bytes.len(), session.size),
            session.version,
            None,
        ));
    }
    Ok(PreparedCommit {
        session,
        bytes,
        agent: Arc::clone(&guard.agent),
        device_id: guard.config.device_id.clone(),
        log: guard.log.clone(),
    })
}

fn active_snapshot(state: &Arc<Mutex<DeliveryState>>) -> (u32, Option<String>) {
    let guard = state.lock().unwrap_or_else(PoisonError::into_inner);
    let store = guard
        .read_store
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    match store.state() {
        Ok(row) => (
            row.active
                .as_ref()
                .map(|release| release.version)
                .unwrap_or(0),
            row.active.as_ref().map(|release| release.sha256.clone()),
        ),
        Err(_) => (0, None),
    }
}

fn clear_session(state: &Arc<Mutex<DeliveryState>>, sha256: &str) {
    let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
    guard.clear_session_for(sha256);
}

fn log_commit(
    log: &Logger,
    device_id: &str,
    version: u32,
    sha256: &str,
    outcome: &str,
    reason: &str,
) {
    log(&format!(
        "OTA delivery commit device={device_id} version={version} sha256={sha256} outcome={outcome} reason={reason}"
    ));
}

struct BeginRequest {
    sha256: String,
    kind: PackageKind,
    target: String,
    version: u32,
    size: u64,
}

struct ChunkRequest {
    sha256: String,
    offset: u64,
    data: String,
}

fn parse_sha256(value: &Value) -> Result<String, String> {
    let sha256 = value
        .get("sha256")
        .and_then(Value::as_str)
        .ok_or_else(|| "sha256 is required".to_string())?;
    if !is_lower_hex_64(sha256) {
        return Err("sha256 must be 64 lowercase hex characters".to_string());
    }
    Ok(sha256.to_string())
}

fn parse_begin(value: &Value) -> Result<BeginRequest, String> {
    let device_id = value.get("device_id").and_then(Value::as_str).unwrap_or("");
    if device_id.is_empty() {
        return Err("device_id is required".to_string());
    }
    let sha256 = parse_sha256(value)?;
    let kind = value
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| "kind is required".to_string())?;
    let kind = PackageKind::parse(kind).map_err(|error| error.to_string())?;
    let target = value
        .get("target")
        .and_then(Value::as_str)
        .ok_or_else(|| "target is required".to_string())?;
    if target.is_empty() {
        return Err("target must not be empty".to_string());
    }
    let version = value
        .get("version")
        .and_then(Value::as_u64)
        .ok_or_else(|| "version is required".to_string())?;
    let version = u32::try_from(version).map_err(|_| "version is out of range".to_string())?;
    if version == 0 {
        return Err("version must be positive".to_string());
    }
    let label = value
        .get("label")
        .and_then(Value::as_str)
        .ok_or_else(|| "label is required".to_string())?;
    if label.is_empty() {
        return Err("label must not be empty".to_string());
    }
    let size = value
        .get("size")
        .and_then(Value::as_u64)
        .ok_or_else(|| "size is required".to_string())?;
    if size == 0 {
        return Err("size must be positive".to_string());
    }
    Ok(BeginRequest {
        sha256,
        kind,
        target: target.to_string(),
        version,
        size,
    })
}

fn parse_chunk(value: &Value) -> Result<ChunkRequest, String> {
    let sha256 = parse_sha256(value)?;
    let offset = value
        .get("offset")
        .and_then(Value::as_u64)
        .ok_or_else(|| "offset is required".to_string())?;
    let data = value
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| "data is required".to_string())?;
    Ok(ChunkRequest {
        sha256,
        offset,
        data: data.to_string(),
    })
}

fn parse_commit(value: &Value) -> Result<String, String> {
    parse_sha256(value)
}

#[derive(Debug, Serialize)]
struct DeviceReply {
    schema: u32,
    outcome: &'static str,
    reason: String,
    detail: String,
    version: u32,
    active_version: u32,
    active_sha256: Option<String>,
}

#[derive(Debug, Serialize)]
struct ChunkOkReply {
    schema: u32,
    outcome: &'static str,
    received: u64,
}

#[derive(Debug, Serialize)]
struct RejectedReply {
    schema: u32,
    outcome: &'static str,
    reason: String,
    detail: String,
}

fn device_reply(
    outcome: &'static str,
    reason: &str,
    detail: &str,
    version: u32,
    state: Option<&StateRow>,
) -> Vec<u8> {
    let active = state.and_then(|row| row.active.as_ref());
    to_bytes(&DeviceReply {
        schema: SCHEMA,
        outcome,
        reason: reason.to_string(),
        detail: detail.to_string(),
        version,
        active_version: active.map(|release| release.version).unwrap_or(0),
        active_sha256: active.map(|release| release.sha256.clone()),
    })
}

fn commit_reply(
    outcome: &'static str,
    reason: &str,
    detail: &str,
    version: u32,
    active_version: u32,
    active_sha256: Option<String>,
) -> Vec<u8> {
    to_bytes(&DeviceReply {
        schema: SCHEMA,
        outcome,
        reason: reason.to_string(),
        detail: detail.to_string(),
        version,
        active_version,
        active_sha256,
    })
}

fn rejected_reply(reason: &str, detail: &str) -> Vec<u8> {
    to_bytes(&RejectedReply {
        schema: SCHEMA,
        outcome: "rejected",
        reason: reason.to_string(),
        detail: detail.to_string(),
    })
}

fn to_bytes<T: Serialize>(value: &T) -> Vec<u8> {
    serde_json::to_vec(value).unwrap_or_else(|_| {
        b"{\"schema\":1,\"outcome\":\"rejected\",\"reason\":\"invalid\",\"detail\":\"reply encoding failed\"}".to_vec()
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::install::{self, Agent};
    use crate::store::{AgentState, Store};
    use std::sync::Mutex as StdMutex;

    fn test_trust_store() -> ota::TrustStore {
        let bytes = include_bytes!("../../../bench/fixtures/ota/test-trusted-keys.json");
        ota::TrustStore::from_json_bytes(bytes).unwrap()
    }

    fn fixture_bytes(name: &str) -> Vec<u8> {
        std::fs::read(format!("../../bench/fixtures/ota/{name}")).unwrap()
    }

    struct Fixture {
        dir: tempfile::TempDir,
        state: Arc<Mutex<DeliveryState>>,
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
        let state = Arc::new(Mutex::new(DeliveryState::new(
            root.join("incoming"),
            config,
            handle,
            read_store,
            log,
        )));
        Fixture { dir, state, logs }
    }

    fn log_text(logs: &Arc<StdMutex<Vec<String>>>) -> String {
        logs.lock().unwrap().join("\n")
    }

    fn reply_json(reply: Vec<u8>) -> Value {
        serde_json::from_slice(&reply).unwrap()
    }

    async fn query(fx: &Fixture, value: Value) -> Option<Value> {
        process_query(&fx.state, &serde_json::to_vec(&value).unwrap())
            .await
            .map(reply_json)
    }

    fn begin_json(bytes: &[u8], version: u32, target: &str) -> Value {
        serde_json::json!({
            "schema": 1,
            "op": "begin",
            "device_id": "pi-gateway-01",
            "sha256": sha256_hex(bytes),
            "kind": "pi-os",
            "target": target,
            "version": version,
            "label": format!("0.{version}.0"),
            "size": bytes.len(),
        })
    }

    fn chunk_json(sha256: &str, offset: u64, data: &[u8]) -> Value {
        serde_json::json!({
            "schema": 1,
            "op": "chunk",
            "sha256": sha256,
            "offset": offset,
            "data": BASE64_STANDARD.encode(data),
        })
    }

    fn commit_json(sha256: &str) -> Value {
        serde_json::json!({
            "schema": 1,
            "op": "commit",
            "sha256": sha256,
        })
    }

    async fn deliver(fx: &Fixture, bytes: &[u8], version: u32, chunk_size: usize) -> Value {
        let sha = sha256_hex(bytes);
        let begin = query(fx, begin_json(bytes, version, "pi-gateway"))
            .await
            .unwrap();
        assert_eq!(begin["outcome"], "ready", "{begin}");
        let mut offset = 0;
        while offset < bytes.len() {
            let end = (offset + chunk_size).min(bytes.len());
            let reply = query(fx, chunk_json(&sha, offset as u64, &bytes[offset..end]))
                .await
                .unwrap();
            assert_eq!(reply["outcome"], "chunk_ok", "{reply}");
            assert_eq!(reply["received"], end as u64);
            offset = end;
        }
        query(fx, commit_json(&sha)).await.unwrap()
    }

    fn device_state(fx: &Fixture) -> StateRow {
        fx.state
            .lock()
            .unwrap()
            .read_store
            .lock()
            .unwrap()
            .state()
            .unwrap()
    }

    #[tokio::test]
    async fn begin_chunk_commit_installs_package_and_logs() {
        let fx = fixture();
        let bytes = fixture_bytes("pi-os-v1.nixyota");
        let sha = sha256_hex(&bytes);
        let begin = query(&fx, begin_json(&bytes, 1, "pi-gateway"))
            .await
            .unwrap();
        assert_eq!(begin["schema"], 1);
        assert_eq!(begin["outcome"], "ready");
        assert_eq!(begin["reason"], "");
        assert_eq!(begin["version"], 1);
        assert_eq!(begin["active_version"], 0);
        assert!(begin["active_sha256"].is_null());
        // Two chunks to exercise offsets.
        let split = bytes.len() / 2;
        let first = query(&fx, chunk_json(&sha, 0, &bytes[..split]))
            .await
            .unwrap();
        assert_eq!(first["outcome"], "chunk_ok");
        assert_eq!(first["received"], split as u64);
        let second = query(&fx, chunk_json(&sha, split as u64, &bytes[split..]))
            .await
            .unwrap();
        assert_eq!(second["outcome"], "chunk_ok");
        assert_eq!(second["received"], bytes.len() as u64);
        let commit = query(&fx, commit_json(&sha)).await.unwrap();
        assert_eq!(commit["schema"], 1);
        assert_eq!(commit["outcome"], "installed");
        assert_eq!(commit["reason"], "");
        assert_eq!(commit["detail"], "health check passed");
        assert_eq!(commit["version"], 1);
        assert_eq!(commit["active_version"], 1);
        assert_eq!(commit["active_sha256"], sha);
        let state = device_state(&fx);
        assert_eq!(state.state, AgentState::Active);
        assert_eq!(state.active.as_ref().unwrap().version, 1);
        assert_eq!(state.active.as_ref().unwrap().sha256, sha);
        // The incoming temp file is removed after commit.
        assert!(
            !fx.dir
                .path()
                .join("incoming")
                .join(format!("{sha}.part"))
                .exists()
        );
        let logs = log_text(&fx.logs);
        assert!(logs.contains(&format!(
            "OTA delivery begin device=pi-gateway-01 version=1 sha256={sha} outcome=ready reason="
        )));
        assert!(logs.contains(&format!(
            "OTA delivery commit device=pi-gateway-01 version=1 sha256={sha} outcome=installed reason="
        )));
        assert!(logs.contains(&format!("OTA package verified version=1 sha256={sha}")));
        assert!(logs.contains("OTA activated version=1 previous=none"));
    }

    #[tokio::test]
    async fn non_matching_device_id_is_ignored_without_reply() {
        let fx = fixture();
        let bytes = fixture_bytes("pi-os-v1.nixyota");
        let sha = sha256_hex(&bytes);
        let mut begin = begin_json(&bytes, 1, "pi-gateway");
        begin["device_id"] = serde_json::json!("pi-gateway-02");
        assert!(query(&fx, begin).await.is_none());
        // Explicit device_id on chunk/commit is honored the same way.
        let mut chunk = chunk_json(&sha, 0, &bytes);
        chunk["device_id"] = serde_json::json!("pi-gateway-02");
        assert!(query(&fx, chunk).await.is_none());
        let mut commit = commit_json(&sha);
        commit["device_id"] = serde_json::json!("pi-gateway-02");
        assert!(query(&fx, commit).await.is_none());
        // Matching device_id proceeds.
        let begin = query(&fx, begin_json(&bytes, 1, "pi-gateway"))
            .await
            .unwrap();
        assert_eq!(begin["outcome"], "ready");
    }

    #[tokio::test]
    async fn begin_have_and_rejected_reasons() {
        let fx = fixture();
        let v5 = fixture_bytes("pi-os-v5.nixyota");
        let sha5 = sha256_hex(&v5);
        let commit = deliver(&fx, &v5, 5, 16_384).await;
        assert_eq!(commit["outcome"], "installed");

        // Same version and sha256 is already active -> have.
        let have = query(&fx, begin_json(&v5, 5, "pi-gateway")).await.unwrap();
        assert_eq!(have["outcome"], "have");
        assert_eq!(have["version"], 5);
        assert_eq!(have["active_version"], 5);
        assert_eq!(have["active_sha256"], sha5);
        let logs = log_text(&fx.logs);
        assert!(logs.contains(&format!(
            "OTA delivery begin device=pi-gateway-01 version=5 sha256={sha5} outcome=have reason="
        )));
        assert!(logs.contains(&format!("OTA already installed version=5 sha256={sha5}")));
        assert_eq!(device_state(&fx).detail, "already_installed");

        // Same version, different bytes -> version_conflict.
        let v5_other = fixture_bytes("pi-os-v5-other.nixyota");
        let conflict = query(&fx, begin_json(&v5_other, 5, "pi-gateway"))
            .await
            .unwrap();
        assert_eq!(conflict["outcome"], "rejected");
        assert_eq!(conflict["reason"], "version_conflict");
        assert_eq!(conflict["active_version"], 5);
        assert_eq!(conflict["active_sha256"], sha5);

        // Older version -> downgrade.
        let v1 = fixture_bytes("pi-os-v1.nixyota");
        let downgrade = query(&fx, begin_json(&v1, 1, "pi-gateway")).await.unwrap();
        assert_eq!(downgrade["outcome"], "rejected");
        assert_eq!(downgrade["reason"], "downgrade");

        // Wrong target -> wrong_target.
        let v3 = fixture_bytes("pi-os-v3-wrong-target.nixyota");
        let wrong = query(&fx, begin_json(&v3, 3, "pi-gateway-02"))
            .await
            .unwrap();
        assert_eq!(wrong["outcome"], "rejected");
        assert_eq!(wrong["reason"], "wrong_target");

        // Declared size above the agent cap -> too_large.
        let mut too_large = begin_json(&v5, 5, "pi-gateway");
        too_large["size"] = serde_json::json!(u64::MAX);
        let too_large = query(&fx, too_large).await.unwrap();
        assert_eq!(too_large["outcome"], "rejected");
        assert_eq!(too_large["reason"], "too_large");

        let logs = log_text(&fx.logs);
        assert!(logs.contains(&format!(
            "OTA delivery begin device=pi-gateway-01 version=5 sha256={} outcome=rejected reason=version_conflict",
            sha256_hex(&v5_other)
        )));
        assert!(logs.contains(&format!(
            "OTA package rejected version=5 sha256={} reason=version_conflict",
            sha256_hex(&v5_other)
        )));
        assert!(logs.contains("OTA package rejected version=1 sha256="));
        assert!(logs.contains("reason=downgrade"));
        assert!(logs.contains("reason=wrong_target"));
        assert!(logs.contains("reason=too_large"));
        // Rejected begin changes neither the active release nor the state.
        let state = device_state(&fx);
        assert_eq!(state.active.as_ref().unwrap().version, 5);
        assert_eq!(state.state, AgentState::Active);
        assert_eq!(state.failed, None);
    }

    #[tokio::test]
    async fn refused_begin_does_not_block_later_updates() {
        let fx = fixture();
        let v1 = fixture_bytes("pi-os-v1.nixyota");
        let installed = deliver(&fx, &v1, 1, 1000).await;
        assert_eq!(installed["outcome"], "installed");
        let before = device_state(&fx);

        // Unsigned metadata naming the highest version, for another target.
        let refused = query(&fx, begin_json(&[1, 2, 3], u32::MAX, "pi-gateway-02"))
            .await
            .unwrap();
        assert_eq!(refused["outcome"], "rejected");
        assert_eq!(refused["reason"], "wrong_target");
        assert_eq!(device_state(&fx), before);

        // Bytes that fail verification on commit do not raise the floor either.
        let mut tampered = fixture_bytes("pi-os-v5.nixyota");
        let last = tampered.len() - 1;
        tampered[last] ^= 1;
        let refused = deliver(&fx, &tampered, 5, 1000).await;
        assert_eq!(refused["outcome"], "rejected");
        assert_eq!(device_state(&fx).failed, None);

        let v5 = fixture_bytes("pi-os-v5.nixyota");
        let installed = deliver(&fx, &v5, 5, 1000).await;
        assert_eq!(installed["outcome"], "installed");
    }

    #[tokio::test]
    async fn an_abandoned_delivery_gives_way_to_another_package() {
        let fx = fixture();
        let v1 = fixture_bytes("pi-os-v1.nixyota");
        let v5 = fixture_bytes("pi-os-v5.nixyota");
        let begin = |bytes: &[u8], version, now_ms| {
            let request = begin_json(bytes, version, "pi-gateway");
            let mut state = fx.state.lock().unwrap();
            reply_json(state.handle_begin(&request, now_ms))
        };
        assert_eq!(begin(&v1, 1, 0)["outcome"], "ready");
        let chunk = chunk_json(&sha256_hex(&v1), 0, &v1[..100]);
        let accepted = fx.state.lock().unwrap().handle_chunk(&chunk, 20_000);
        assert_eq!(reply_json(accepted)["outcome"], "chunk_ok");

        // The accepted chunk keeps the session alive.
        let busy = begin(&v5, 5, 20_000 + SESSION_IDLE_TIMEOUT_MS - 1);
        assert_eq!(busy["reason"], "busy");
        let ready = begin(&v5, 5, 20_000 + SESSION_IDLE_TIMEOUT_MS);
        assert_eq!(ready["outcome"], "ready");
        let part = |bytes: &[u8]| {
            fx.dir
                .path()
                .join("incoming")
                .join(format!("{}.part", sha256_hex(bytes)))
        };
        assert!(!part(&v1).exists());
        assert!(part(&v5).exists());
        assert!(log_text(&fx.logs).contains("OTA delivery abandoned device=pi-gateway-01"));
        // The first phone is told to start over.
        let late = fx
            .state
            .lock()
            .unwrap()
            .handle_chunk(&chunk, 20_000 + SESSION_IDLE_TIMEOUT_MS);
        assert_eq!(reply_json(late)["reason"], "no_begin");
    }

    #[tokio::test]
    async fn begin_failed_unchanged_after_rollback() {
        let fx = fixture();
        let v1 = fixture_bytes("pi-os-v1.nixyota");
        assert_eq!(deliver(&fx, &v1, 1, 16_384).await["outcome"], "installed");
        let v4 = fixture_bytes("pi-os-v4-bad-health.nixyota");
        let commit = deliver(&fx, &v4, 4, 16_384).await;
        assert_eq!(commit["outcome"], "rolled_back");
        assert_eq!(commit["reason"], "health_check_failed");
        assert_eq!(commit["active_version"], 1);
        assert_eq!(commit["active_sha256"], sha256_hex(&v1));
        let state = device_state(&fx);
        assert_eq!(state.state, AgentState::RolledBack);
        assert_eq!(state.failed.as_ref().unwrap().version, 4);
        // Re-delivering the same failed package is rejected failed_unchanged.
        let again = query(&fx, begin_json(&v4, 4, "pi-gateway")).await.unwrap();
        assert_eq!(again["outcome"], "rejected");
        assert_eq!(again["reason"], "failed_unchanged");
        assert!(log_text(&fx.logs).contains("reason=failed_unchanged"));
        // A newer version is accepted again (state becomes ready, not busy).
        let v5 = fixture_bytes("pi-os-v5.nixyota");
        let ready = query(&fx, begin_json(&v5, 5, "pi-gateway")).await.unwrap();
        assert_eq!(ready["outcome"], "ready");
        assert_eq!(ready["active_version"], 1);
    }

    #[tokio::test]
    async fn chunk_checks_offsets_sizes_base64_and_no_begin() {
        let fx = fixture();
        let bytes = fixture_bytes("pi-os-v1.nixyota");
        let sha = sha256_hex(&bytes);
        // Chunk before begin -> no_begin.
        let reply = query(&fx, chunk_json(&sha, 0, &bytes[..10])).await.unwrap();
        assert_eq!(reply["outcome"], "rejected");
        assert_eq!(reply["reason"], "no_begin");
        let begin = query(&fx, begin_json(&bytes, 1, "pi-gateway"))
            .await
            .unwrap();
        assert_eq!(begin["outcome"], "ready");
        // Wrong offset -> chunk_offset.
        let reply = query(&fx, chunk_json(&sha, 5, &bytes[..10])).await.unwrap();
        assert_eq!(reply["outcome"], "rejected");
        assert_eq!(reply["reason"], "chunk_offset");
        // Different sha256 -> no_begin.
        let reply = query(&fx, chunk_json(&"0".repeat(64), 0, &bytes[..10]))
            .await
            .unwrap();
        assert_eq!(reply["outcome"], "rejected");
        assert_eq!(reply["reason"], "no_begin");
        // Invalid base64 -> invalid.
        let mut bad = chunk_json(&sha, 0, &bytes[..10]);
        bad["data"] = serde_json::json!("!!!not-base64!!!");
        let reply = query(&fx, bad).await.unwrap();
        assert_eq!(reply["outcome"], "rejected");
        assert_eq!(reply["reason"], "invalid");
        // Oversized chunk (> 65536 bytes) -> chunk_too_large.
        let big = vec![0u8; MAX_CHUNK_BYTES + 1];
        let reply = query(&fx, chunk_json(&sha, 0, &big)).await.unwrap();
        assert_eq!(reply["outcome"], "rejected");
        assert_eq!(reply["reason"], "chunk_too_large");
        // Empty chunk -> chunk_too_large.
        let reply = query(&fx, chunk_json(&sha, 0, &[])).await.unwrap();
        assert_eq!(reply["outcome"], "rejected");
        assert_eq!(reply["reason"], "chunk_too_large");
        // Chunk beyond the declared size -> chunk_too_large.
        let small = serde_json::json!({
            "schema": 1, "op": "begin", "device_id": "pi-gateway-01",
            "sha256": sha, "kind": "pi-os", "target": "pi-gateway",
            "version": 1, "label": "0.1.0", "size": 4,
        });
        assert_eq!(query(&fx, small).await.unwrap()["outcome"], "ready");
        let reply = query(&fx, chunk_json(&sha, 0, &bytes[..10])).await.unwrap();
        assert_eq!(reply["outcome"], "rejected");
        assert_eq!(reply["reason"], "chunk_too_large");
        // A valid chunk still works after the rejected attempts.
        let reply = query(&fx, chunk_json(&sha, 0, &bytes[..4])).await.unwrap();
        assert_eq!(reply["outcome"], "chunk_ok");
        assert_eq!(reply["received"], 4);
        // Chunks cannot exceed the declared size even at the right offset.
        let reply = query(&fx, chunk_json(&sha, 4, &bytes[..1])).await.unwrap();
        assert_eq!(reply["outcome"], "rejected");
        assert_eq!(reply["reason"], "chunk_too_large");
    }

    #[tokio::test]
    async fn commit_requires_complete_begin_and_matching_hash() {
        let fx = fixture();
        let bytes = fixture_bytes("pi-os-v1.nixyota");
        let sha = sha256_hex(&bytes);
        // Commit before begin -> no_begin.
        let reply = query(&fx, commit_json(&sha)).await.unwrap();
        assert_eq!(reply["outcome"], "rejected");
        assert_eq!(reply["reason"], "no_begin");
        // Begin then commit without chunks -> incomplete.
        assert_eq!(
            query(&fx, begin_json(&bytes, 1, "pi-gateway"))
                .await
                .unwrap()["outcome"],
            "ready"
        );
        let reply = query(&fx, commit_json(&sha)).await.unwrap();
        assert_eq!(reply["outcome"], "rejected");
        assert_eq!(reply["reason"], "incomplete");
        // Commit with a different sha256 -> no_begin.
        let reply = query(&fx, commit_json(&"1".repeat(64))).await.unwrap();
        assert_eq!(reply["outcome"], "rejected");
        assert_eq!(reply["reason"], "no_begin");
        // Deliver corrupted bytes of the right length: commit rejects hash_mismatch.
        let mut corrupted = bytes.clone();
        let last = corrupted.len() - 1;
        corrupted[last] = corrupted[last].wrapping_add(1);
        let begin = query(&fx, begin_json(&bytes, 1, "pi-gateway"))
            .await
            .unwrap();
        assert_eq!(begin["outcome"], "ready");
        let chunk = query(&fx, chunk_json(&sha, 0, &corrupted)).await.unwrap();
        assert_eq!(chunk["outcome"], "chunk_ok");
        let reply = query(&fx, commit_json(&sha)).await.unwrap();
        assert_eq!(reply["outcome"], "rejected");
        assert_eq!(reply["reason"], "hash_mismatch");
        assert!(log_text(&fx.logs).contains(&format!(
            "OTA delivery commit device=pi-gateway-01 version=1 sha256={sha} outcome=rejected reason=hash_mismatch"
        )));
        assert_eq!(device_state(&fx).state, AgentState::Idle);
        // A syntactically valid but badly signed package is rejected by install.
        let tampered_sha = sha256_hex(&corrupted);
        let begin = query(&fx, begin_json(&corrupted, 1, "pi-gateway"))
            .await
            .unwrap();
        assert_eq!(begin["outcome"], "ready");
        let chunk = query(&fx, chunk_json(&tampered_sha, 0, &corrupted))
            .await
            .unwrap();
        assert_eq!(chunk["outcome"], "chunk_ok");
        let reply = query(&fx, commit_json(&tampered_sha)).await.unwrap();
        assert_eq!(reply["outcome"], "rejected");
        assert_eq!(reply["reason"], "invalid_signature");
        let state = device_state(&fx);
        assert_eq!(state.state, AgentState::Failed);
        assert_eq!(state.detail, "rejected:invalid_signature");
        assert!(log_text(&fx.logs).contains(&format!(
            "OTA delivery commit device=pi-gateway-01 version=1 sha256={tampered_sha} outcome=rejected reason=invalid_signature"
        )));
    }

    #[tokio::test]
    async fn commit_replies_rolled_back_and_already_installed() {
        let fx = fixture();
        let v1 = fixture_bytes("pi-os-v1.nixyota");
        let sha1 = sha256_hex(&v1);
        assert_eq!(deliver(&fx, &v1, 1, 16_384).await["outcome"], "installed");
        // Roll back v4.
        let v4 = fixture_bytes("pi-os-v4-bad-health.nixyota");
        let sha4 = sha256_hex(&v4);
        let reply = deliver(&fx, &v4, 4, 16_384).await;
        assert_eq!(reply["outcome"], "rolled_back");
        assert_eq!(reply["reason"], "health_check_failed");
        assert_eq!(reply["detail"], "health_check_failed");
        assert_eq!(reply["version"], 4);
        assert_eq!(reply["active_version"], 1);
        assert_eq!(reply["active_sha256"], sha1);
        assert!(log_text(&fx.logs).contains(&format!(
            "OTA delivery commit device=pi-gateway-01 version=4 sha256={sha4} outcome=rolled_back reason=health_check_failed"
        )));
        // Begin v5, then install v5 through the agent (simulating a fleet
        // update winning the race); the phone commit is an idempotent ack.
        let v5 = fixture_bytes("pi-os-v5.nixyota");
        let sha5 = sha256_hex(&v5);
        assert_eq!(
            query(&fx, begin_json(&v5, 5, "pi-gateway")).await.unwrap()["outcome"],
            "ready"
        );
        assert_eq!(
            query(&fx, chunk_json(&sha5, 0, &v5)).await.unwrap()["outcome"],
            "chunk_ok"
        );
        let outcome = fx
            .state
            .lock()
            .unwrap()
            .agent
            .lock()
            .install_package_bytes(&v5, 5000);
        assert_eq!(outcome.outcome, InstallOutcomeKind::Installed);
        let reply = query(&fx, commit_json(&sha5)).await.unwrap();
        assert_eq!(reply["outcome"], "installed");
        assert_eq!(reply["detail"], "already_installed");
        assert_eq!(reply["version"], 5);
        assert_eq!(reply["active_version"], 5);
        assert_eq!(reply["active_sha256"], sha5);
        assert!(log_text(&fx.logs).contains("OTA already installed version=5 sha256="));
    }

    struct LockHolder {
        release: std::sync::mpsc::Sender<()>,
        handle: std::thread::JoinHandle<()>,
    }

    impl LockHolder {
        fn release(self) {
            let _ = self.release.send(());
            let _ = self.handle.join();
        }
    }

    /// Holds the agent mutex on a helper thread (simulating a fleet install)
    /// until [`LockHolder::release`] is called.
    fn hold_agent_lock(agent: &Arc<AgentHandle>) -> LockHolder {
        let agent = Arc::clone(agent);
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _guard = agent.lock();
            let _ = locked_tx.send(());
            let _ = release_rx.recv();
        });
        locked_rx.recv().unwrap();
        LockHolder {
            release: release_tx,
            handle,
        }
    }

    #[tokio::test]
    async fn concurrent_install_returns_busy_and_have() {
        let fx = fixture();
        let v1 = fixture_bytes("pi-os-v1.nixyota");
        let sha1 = sha256_hex(&v1);
        // Begin a delivery and send the whole package.
        assert_eq!(
            query(&fx, begin_json(&v1, 1, "pi-gateway")).await.unwrap()["outcome"],
            "ready"
        );
        assert_eq!(
            query(&fx, chunk_json(&sha1, 0, &v1)).await.unwrap()["outcome"],
            "chunk_ok"
        );
        let agent = {
            let guard = fx.state.lock().unwrap();
            Arc::clone(&guard.agent)
        };
        // Simulate another install (fleet update) holding the agent mutex.
        let held = hold_agent_lock(&agent);
        // A second begin is rejected busy (another update is in progress).
        let v5 = fixture_bytes("pi-os-v5.nixyota");
        let begin = query(&fx, begin_json(&v5, 5, "pi-gateway")).await.unwrap();
        assert_eq!(begin["outcome"], "rejected");
        assert_eq!(begin["reason"], "busy");
        // A metadata-rejected begin also reports busy while the lock is held.
        let v3 = fixture_bytes("pi-os-v3-wrong-target.nixyota");
        let rejected = query(&fx, begin_json(&v3, 3, "pi-gateway-02"))
            .await
            .unwrap();
        assert_eq!(rejected["outcome"], "rejected");
        assert_eq!(rejected["reason"], "busy");
        // A concurrent commit is rejected busy and keeps the session.
        let commit = query(&fx, commit_json(&sha1)).await.unwrap();
        assert_eq!(commit["outcome"], "rejected");
        assert_eq!(commit["reason"], "busy");
        held.release();
        // Install v1, then hold the lock again: begin v1 is have.
        assert_eq!(
            fx.state
                .lock()
                .unwrap()
                .agent
                .lock()
                .install_package_bytes(&v1, 2000)
                .outcome,
            InstallOutcomeKind::Installed
        );
        let held = hold_agent_lock(&agent);
        let have = query(&fx, begin_json(&v1, 1, "pi-gateway")).await.unwrap();
        assert_eq!(have["outcome"], "have");
        assert_eq!(have["active_version"], 1);
        assert_eq!(have["active_sha256"], sha1);
        held.release();
        let logs = log_text(&fx.logs);
        assert!(logs.contains("OTA delivery begin device=pi-gateway-01 version=5"));
        assert!(logs.contains("outcome=rejected reason=busy"));
        assert!(logs.contains(&format!(
            "OTA delivery commit device=pi-gateway-01 version=1 sha256={sha1} outcome=rejected reason=busy"
        )));
        // After the lock is released, a fresh begin + commit installs.
        let v5_reply = deliver(&fx, &v5, 5, 16_384).await;
        assert_eq!(v5_reply["outcome"], "installed");
    }

    #[tokio::test]
    async fn malformed_requests_get_rejected_replies() {
        let fx = fixture();
        assert!(process_query(&fx.state, b"not json").await.is_some());
        let reply = query(&fx, serde_json::json!({"schema": 2, "op": "begin"}))
            .await
            .unwrap();
        assert_eq!(reply["outcome"], "rejected");
        assert_eq!(reply["reason"], "invalid");
        let reply = query(&fx, serde_json::json!({"schema": 1, "op": "bogus"}))
            .await
            .unwrap();
        assert_eq!(reply["reason"], "invalid");
        let reply = query(
            &fx,
            serde_json::json!({"schema": 1, "op": "begin", "device_id": "pi-gateway-01"}),
        )
        .await
        .unwrap();
        assert_eq!(reply["outcome"], "rejected");
        assert_eq!(reply["reason"], "invalid");
        let reply = query(
            &fx,
            serde_json::json!({"schema": 1, "op": "begin", "device_id": 7}),
        )
        .await
        .unwrap();
        assert_eq!(reply["reason"], "invalid");
        let reply = query(
            &fx,
            serde_json::json!({"schema": 1, "op": "commit", "sha256": "abc"}),
        )
        .await
        .unwrap();
        assert_eq!(reply["reason"], "invalid");
    }
}
