//! Durable fleet reading, fault, config, OTA, and advisory state store backed
//! by bundled SQLite.
//!
//! The crate owns the fleet server's `readings`, `faults`, config, signed-OTA,
//! and `advisories` tables and their versioned SQL migrations under
//! `migrations/`. [`Storage::open`] applies pending migrations with
//! `PRAGMA user_version`, and [`Storage::ingest`] inserts idempotently on the
//! source-assigned `(node_id, record_id)` key so gateway replays never create
//! duplicate rows. The OTA methods implement the canary rollout, heartbeat,
//! delivery-ack, and stale-sweep rules of `docs/m4-signed-ota.md` §4.5.1. The
//! advisory methods implement the `docs/m5-scale-analytics.md` §4.6.1 advisory
//! store and the optional oldest-first readings/advisories caps.

use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use node_faults::{Fault, FaultKind};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params, types::Type};
use wire_protocol::{NodeId, Reading, RecordId};

/// Ordered schema migrations loaded at compile time.
///
/// Each entry's 1-based position is the `PRAGMA user_version` recorded in the
/// same transaction that applies it.
const MIGRATIONS: &[(&str, &str)] = &[
    (
        "0001_readings",
        include_str!("../migrations/0001_readings.sql"),
    ),
    ("0002_faults", include_str!("../migrations/0002_faults.sql")),
    (
        "0003_configs",
        include_str!("../migrations/0003_configs.sql"),
    ),
    ("0004_ota", include_str!("../migrations/0004_ota.sql")),
    (
        "0005_advisories",
        include_str!("../migrations/0005_advisories.sql"),
    ),
    (
        "0006_rollout_cancel",
        include_str!("../migrations/0006_rollout_cancel.sql"),
    ),
];

/// Busy timeout for SQLite lock contention, in milliseconds.
const BUSY_TIMEOUT_MS: u64 = 5000;

/// Outcome of a [`Storage::ingest`] call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngestOutcome {
    /// The reading was committed as a new row.
    Inserted,
    /// A row with the same node and record IDs already existed; nothing
    /// changed.
    Duplicate,
}

/// Desired reporting configuration for a node: what the cloud (or an
/// accepted phone request) last asked the node to apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesiredConfig {
    /// Target node.
    pub node: NodeId,
    /// Positive revision number assigned by the configuration authority.
    pub revision: u32,
    /// Positive reporting interval in milliseconds.
    pub interval_ms: u32,
    /// When the desired config was requested, in milliseconds since the
    /// epoch.
    pub requested_at_ms: i64,
}

/// Reporting configuration confirmed as applied by the node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedConfig {
    /// Confirming node.
    pub node: NodeId,
    /// Applied revision.
    pub revision: u32,
    /// Applied reporting interval in milliseconds.
    pub interval_ms: u32,
    /// When the node confirmed application, in milliseconds since the
    /// epoch.
    pub applied_at_ms: i64,
}

/// Why [`Storage::request_desired`] rejected a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectReason {
    /// `base_revision` did not match the current desired revision (0 when
    /// absent).
    BaseMismatch,
    /// `revision` was not newer than `max(current desired, current
    /// applied)`.
    RevisionNotNewer,
}

/// Outcome of [`Storage::request_desired`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesiredResult {
    /// The desired config was accepted and durably upserted. `desired` is
    /// the new row and `applied` is the current applied snapshot.
    Accepted {
        /// The accepted (upserted) desired config.
        desired: DesiredConfig,
        /// The applied config snapshot at request time.
        applied: Option<AppliedConfig>,
    },
    /// The request was rejected; no write happened. `desired` and
    /// `applied` are the current snapshots.
    Rejected {
        /// Why the request was rejected.
        reason: RejectReason,
        /// The current desired config snapshot, if any.
        desired: Option<DesiredConfig>,
        /// The current applied config snapshot, if any.
        applied: Option<AppliedConfig>,
    },
}

/// Kind of OTA package or device: a `pi-os` host bundle or an `stm32-node`
/// MCU firmware image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OtaKind {
    /// `pi-os` host/Pi release bundle.
    PiOs,
    /// `stm32-node` MCU firmware image.
    Stm32Node,
}

impl OtaKind {
    /// String stored in SQLite and sent on the wire.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PiOs => "pi-os",
            Self::Stm32Node => "stm32-node",
        }
    }
}

impl fmt::Display for OtaKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for OtaKind {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "pi-os" => Ok(Self::PiOs),
            "stm32-node" => Ok(Self::Stm32Node),
            other => Err(format!("unknown OTA kind {other:?}")),
        }
    }
}

/// State of an OTA device as reported in its heartbeat (`ota_devices.state`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DeviceState {
    /// No active release and no update in progress.
    Idle,
    /// An update is activating and its health check is pending.
    Activating,
    /// The active release is confirmed healthy.
    Active,
    /// An update failed its health check and the previous release was restored.
    RolledBack,
    /// An update was rejected or failed without activation.
    Failed,
}

impl DeviceState {
    /// String stored in SQLite and sent on the wire.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Activating => "activating",
            Self::Active => "active",
            Self::RolledBack => "rolled_back",
            Self::Failed => "failed",
        }
    }
}

impl fmt::Display for DeviceState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for DeviceState {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "idle" => Ok(Self::Idle),
            "activating" => Ok(Self::Activating),
            "active" => Ok(Self::Active),
            "rolled_back" => Ok(Self::RolledBack),
            "failed" => Ok(Self::Failed),
            other => Err(format!("unknown device state {other:?}")),
        }
    }
}

/// State of an OTA rollout (`ota_rollouts.state`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RolloutState {
    /// Devices may still be offered the package.
    InProgress,
    /// A device reported `rolled_back`/`failed`, or its heartbeat went stale.
    Paused,
    /// Every listed device is active at the rollout version.
    Completed,
    /// Ended by a request; it offers nothing any more.
    Cancelled,
}

impl RolloutState {
    /// String stored in SQLite and sent on the wire.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InProgress => "in_progress",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
        }
    }
}

impl fmt::Display for RolloutState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RolloutState {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "in_progress" => Ok(Self::InProgress),
            "paused" => Ok(Self::Paused),
            "completed" => Ok(Self::Completed),
            "cancelled" => Ok(Self::Cancelled),
            other => Err(format!("unknown rollout state {other:?}")),
        }
    }
}

/// Per-device state within a rollout (`ota_rollout_devices.state`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RolloutDeviceState {
    /// Listed in the rollout but not yet offered the package.
    Pending,
    /// Offered the package; the device is downloading or activating it.
    InProgress,
    /// The device reported `active` at the rollout version.
    Active,
    /// The device reported `rolled_back`.
    RolledBack,
    /// The device reported `failed`.
    Failed,
}

impl RolloutDeviceState {
    /// String stored in SQLite and sent on the wire.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Active => "active",
            Self::RolledBack => "rolled_back",
            Self::Failed => "failed",
        }
    }
}

impl fmt::Display for RolloutDeviceState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RolloutDeviceState {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "pending" => Ok(Self::Pending),
            "in_progress" => Ok(Self::InProgress),
            "active" => Ok(Self::Active),
            "rolled_back" => Ok(Self::RolledBack),
            "failed" => Ok(Self::Failed),
            other => Err(format!("unknown rollout device state {other:?}")),
        }
    }
}

/// Whether a device's last heartbeat is within the timeout window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HeartbeatHealth {
    /// Last heartbeat is at most `timeout_ms` old.
    Online,
    /// Last heartbeat is older than `timeout_ms`.
    Stale,
}

impl HeartbeatHealth {
    /// String used in `GET /ota/status`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Online => "online",
            Self::Stale => "stale",
        }
    }
}

impl fmt::Display for HeartbeatHealth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why a rollout was paused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PauseReason {
    /// A device reported `rolled_back`.
    RolledBack,
    /// A device reported `failed`.
    Failed,
    /// A stale heartbeat sweep found a silent device in an in-progress rollout.
    HeartbeatStale,
}

impl PauseReason {
    /// String used in `OTA rollout paused` log lines.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RolledBack => "rolled_back",
            Self::Failed => "failed",
            Self::HeartbeatStale => "heartbeat_stale",
        }
    }
}

impl fmt::Display for PauseReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Outcome of a phone `delivery_ack` report (`installed`, `rolled_back`, or
/// `failed`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DeliveryOutcome {
    /// The new release is active.
    Installed,
    /// The health check failed and the previous release was restored.
    RolledBack,
    /// The package was rejected without changing the active release.
    Failed,
}

impl DeliveryOutcome {
    /// String used on the wire and in log lines.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Installed => "installed",
            Self::RolledBack => "rolled_back",
            Self::Failed => "failed",
        }
    }
}

impl fmt::Display for DeliveryOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for DeliveryOutcome {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "installed" => Ok(Self::Installed),
            "rolled_back" => Ok(Self::RolledBack),
            "failed" => Ok(Self::Failed),
            other => Err(format!("unknown delivery outcome {other:?}")),
        }
    }
}

/// Metadata of a stored OTA package: every `ota_packages` column except the
/// raw bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtaPackageMeta {
    /// Lowercase hex SHA-256 of the package bytes (64 characters).
    pub sha256: String,
    /// Package kind.
    pub kind: OtaKind,
    /// Target device family, e.g. `pi-gateway`.
    pub target: String,
    /// Positive package version from the manifest.
    pub version: u32,
    /// Human-readable label from the manifest.
    pub label: String,
    /// Package size in bytes; must equal the stored byte length.
    pub size: u64,
    /// Manifest JSON exactly as stored with the package.
    pub manifest_json: String,
}

/// A stored OTA package: metadata plus the raw `NIXYOTA1` bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtaPackage {
    /// Package metadata.
    pub meta: OtaPackageMeta,
    /// Raw package bytes.
    pub bytes: Vec<u8>,
}

/// Update offer returned in a heartbeat reply (§4.3.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtaUpdateOffer {
    /// Package SHA-256 hex.
    pub sha256: String,
    /// Package kind.
    pub kind: OtaKind,
    /// Package target.
    pub target: String,
    /// Package version.
    pub version: u32,
    /// Package label.
    pub label: String,
    /// Package size in bytes.
    pub size: u64,
}

impl From<&OtaPackageMeta> for OtaUpdateOffer {
    fn from(meta: &OtaPackageMeta) -> Self {
        Self {
            sha256: meta.sha256.clone(),
            kind: meta.kind,
            target: meta.target.clone(),
            version: meta.version,
            label: meta.label.clone(),
            size: meta.size,
        }
    }
}

/// A device heartbeat report (`op: "heartbeat"`, §4.3.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeartbeatReport {
    /// Device id.
    pub device_id: String,
    /// Device kind.
    pub kind: OtaKind,
    /// Device target.
    pub target: String,
    /// Installed version; `0` when no release is active.
    pub installed_version: u32,
    /// Installed package SHA-256; `None` when no release is active.
    pub installed_sha256: Option<String>,
    /// Reported device state.
    pub state: DeviceState,
    /// Reported detail, stored on the device and rollout device rows.
    pub detail: String,
    /// SHA-256 of the package a `failed`, `rolled_back`, or `activating` state
    /// is about; `None` when the agent does not say.
    pub attempt_sha256: Option<String>,
}

/// Result of [`Storage::record_ota_heartbeat`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeartbeatResult {
    /// Update offer when a rollout is eligible for this device; `None`
    /// otherwise.
    pub update: Option<OtaUpdateOffer>,
    /// `true` when the device was previously marked `heartbeat_stale` and the
    /// heartbeat cleared the flag.
    pub recovered: bool,
    /// Rollout state transition caused by this heartbeat, if any.
    pub rollout_event: Option<RolloutEvent>,
}

/// A phone `delivery_ack` report for a package committed by the Pi (§4.3.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryAck {
    /// Device id.
    pub device_id: String,
    /// Device kind.
    pub kind: OtaKind,
    /// Device target.
    pub target: String,
    /// Version of the delivered package.
    pub version: u32,
    /// SHA-256 of the delivered package.
    pub sha256: String,
    /// Outcome reported by the phone from the Pi's commit reply.
    pub outcome: DeliveryOutcome,
    /// Version active on the device after the delivery.
    pub active_version: u32,
    /// SHA-256 active on the device after the delivery, if any.
    pub active_sha256: Option<String>,
    /// Reported detail, stored on the device and rollout device rows.
    pub detail: String,
}

/// An OTA rollout (`ota_rollouts` row) with its per-device states.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rollout {
    /// Row id.
    pub id: i64,
    /// Package kind.
    pub kind: OtaKind,
    /// Package target.
    pub target: String,
    /// Package version.
    pub version: u32,
    /// Package SHA-256 hex.
    pub sha256: String,
    /// Rollout state.
    pub state: RolloutState,
    /// First listed device; its `active` row gates the rest of the rollout.
    pub canary_device: String,
    /// When the rollout was created.
    pub created_at_ms: i64,
    /// When the rollout last changed state.
    pub updated_at_ms: i64,
    /// Listed devices in position order.
    pub devices: Vec<RolloutDevice>,
}

/// Per-device state of a rollout (`ota_rollout_devices` row).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RolloutDevice {
    /// Device id.
    pub device_id: String,
    /// Zero-based position in the rollout's ordered device list.
    pub position: u32,
    /// Rollout device state.
    pub state: RolloutDeviceState,
    /// Last reported detail, or `heartbeat_stale` when the sweep paused the
    /// rollout for this device.
    pub detail: String,
    /// When this row last changed.
    pub updated_at_ms: i64,
}

/// Rollout state transition caused by a heartbeat or delivery ack, for
/// server logging (§4.5.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RolloutEvent {
    /// The rollout was paused by a device report.
    Paused {
        /// Rollout id.
        rollout_id: i64,
        /// Rollout package version.
        version: u32,
        /// Device whose report paused the rollout.
        device_id: String,
        /// Why the rollout paused.
        reason: PauseReason,
    },
    /// Every listed device is active at the rollout version.
    Completed {
        /// Rollout id.
        rollout_id: i64,
        /// Rollout package version.
        version: u32,
    },
}

/// Device status in [`OtaStatus`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtaDeviceStatus {
    /// Device id.
    pub device_id: String,
    /// Device kind.
    pub kind: OtaKind,
    /// Device target.
    pub target: String,
    /// Last reported installed version; `0` when no release is active.
    pub installed_version: u32,
    /// Last reported installed package SHA-256, if any.
    pub installed_sha256: Option<String>,
    /// Last reported device state.
    pub state: DeviceState,
    /// Last reported detail.
    pub detail: String,
    /// Timestamp of the last heartbeat, in milliseconds.
    pub last_heartbeat_at_ms: i64,
    /// `online` when the last heartbeat is within the timeout, else `stale`.
    pub heartbeat: HeartbeatHealth,
}

/// Consistent snapshot returned by [`Storage::ota_status`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtaStatus {
    /// Stored package metadata, oldest upload first.
    pub packages: Vec<OtaPackageMeta>,
    /// Known devices, ordered by device id.
    pub devices: Vec<OtaDeviceStatus>,
    /// Rollouts with their per-device states, ordered by id.
    pub rollouts: Vec<Rollout>,
}

/// Confidence band attached to a stored advisory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConfidenceBand {
    /// High confidence: warm baseline, inside the training envelope, score at
    /// or above the high threshold.
    High,
    /// Medium confidence: warm baseline, inside the training envelope, score
    /// below the high threshold.
    Medium,
    /// Low confidence: warmup incomplete or a novel anomaly.
    Low,
}

impl ConfidenceBand {
    /// String stored in SQLite and sent on the wire.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::High => "high",
            Self::Medium => "medium",
            Self::Low => "low",
        }
    }
}

impl fmt::Display for ConfidenceBand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ConfidenceBand {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "high" => Ok(Self::High),
            "medium" => Ok(Self::Medium),
            "low" => Ok(Self::Low),
            other => Err(format!("unknown confidence band {other:?}")),
        }
    }
}

/// Routing attached to a stored advisory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AdvisoryRouting {
    /// Advisory only: shown as a dashboard advisory alert.
    Advisory,
    /// Needs Human Inspection: low confidence or a novel anomaly.
    NeedsHumanInspection,
}

impl AdvisoryRouting {
    /// String stored in SQLite and sent on the wire.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Advisory => "advisory",
            Self::NeedsHumanInspection => "needs_human_inspection",
        }
    }
}

impl fmt::Display for AdvisoryRouting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AdvisoryRouting {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "advisory" => Ok(Self::Advisory),
            "needs_human_inspection" => Ok(Self::NeedsHumanInspection),
            other => Err(format!("unknown advisory routing {other:?}")),
        }
    }
}

/// A stored advisory emitted by the fleet server's inference engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdvisoryRecord {
    /// Deterministic advisory identifier.
    pub advisory_id: String,
    /// Identifier of the model that produced the advisory.
    pub model_id: String,
    /// Positive version of the model that produced the advisory.
    pub model_version: u32,
    /// Lowercase hex SHA-256 of the model's `model.json` bytes (64 chars).
    pub model_sha256: String,
    /// Node whose reading triggered the advisory.
    pub node: NodeId,
    /// Reading record that triggered the advisory.
    pub record: RecordId,
    /// When the advisory was detected, in milliseconds since the epoch.
    pub detected_at_ms: i64,
    /// Distance score in thousandths of a model sigma.
    pub score_milli_sigma: u64,
    /// Confidence band for the advisory.
    pub confidence: ConfidenceBand,
    /// Routing for the advisory.
    pub routing: AdvisoryRouting,
    /// Human-readable detail line.
    pub detail: String,
}

/// Error returned by [`Storage`] operations.
///
/// Every variant's [`fmt::Display`] output names the database path, except
/// [`StorageError::TaskFailed`], which reports a failed blocking task.
#[derive(Debug)]
pub enum StorageError {
    /// SQLite could not open or create the database file.
    Open {
        /// Database file that was requested.
        path: PathBuf,
        /// Underlying SQLite error.
        source: rusqlite::Error,
    },
    /// The database file's parent directory does not exist.
    MissingParent {
        /// Database file that was requested.
        path: PathBuf,
        /// Parent directory that is missing or is not a directory.
        parent: PathBuf,
    },
    /// The database file uses a schema version newer than this binary knows.
    UnsupportedSchema {
        /// Database file that was opened.
        path: PathBuf,
        /// Schema version stored in `PRAGMA user_version`.
        found: u32,
        /// Highest schema version compiled into this binary.
        supported: u32,
    },
    /// A migration failed; its transaction was rolled back.
    Migration {
        /// Database file being migrated.
        path: PathBuf,
        /// Migration entry name.
        migration: &'static str,
        /// Underlying SQLite error.
        source: rusqlite::Error,
    },
    /// A pragma or SQL statement failed.
    Sqlite {
        /// Database file the statement targeted.
        path: PathBuf,
        /// Underlying SQLite error.
        source: rusqlite::Error,
    },
    /// An OTA argument failed validation before any write happened.
    InvalidOta {
        /// Database file the operation targeted.
        path: PathBuf,
        /// What was invalid.
        detail: String,
    },
    /// A blocking task running a storage operation panicked or was cancelled.
    TaskFailed {
        /// Description of the task join error.
        detail: String,
    },
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Open { path, source } => {
                write!(f, "failed to open storage at {}: {source}", path.display())
            }
            Self::MissingParent { path, parent } => write!(
                f,
                "failed to open storage at {}: parent directory {} does not exist",
                path.display(),
                parent.display()
            ),
            Self::UnsupportedSchema {
                path,
                found,
                supported,
            } => write!(
                f,
                "storage at {} has schema version {found}, newer than the supported version {supported}",
                path.display()
            ),
            Self::Migration {
                path,
                migration,
                source,
            } => write!(
                f,
                "failed to apply migration {migration} to storage at {}: {source}",
                path.display()
            ),
            Self::Sqlite { path, source } => {
                write!(
                    f,
                    "storage operation at {} failed: {source}",
                    path.display()
                )
            }
            Self::InvalidOta { path, detail } => write!(
                f,
                "invalid OTA request for storage at {}: {detail}",
                path.display()
            ),
            Self::TaskFailed { detail } => write!(f, "storage task failed: {detail}"),
        }
    }
}

impl Error for StorageError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Open { source, .. }
            | Self::Migration { source, .. }
            | Self::Sqlite { source, .. } => Some(source),
            Self::MissingParent { .. }
            | Self::UnsupportedSchema { .. }
            | Self::InvalidOta { .. }
            | Self::TaskFailed { .. } => None,
        }
    }
}

/// Why [`Storage::create_ota_rollout`] did not create a new rollout.
///
/// [`RolloutError::Existing`] is not a failure: it reports an identical
/// `in_progress` or `paused` rollout that already exists, so the HTTP layer can
/// reply `200` with the existing rollout instead of `201`.
#[derive(Debug)]
pub enum RolloutError {
    /// No stored package has the requested SHA-256.
    UnknownPackage(String),
    /// The stored package's kind, target, or version differs from the request.
    PackageMismatch {
        /// Requested kind.
        kind: OtaKind,
        /// Requested target.
        target: String,
        /// Requested version.
        version: u32,
        /// Stored package kind.
        package_kind: OtaKind,
        /// Stored package target.
        package_target: String,
        /// Stored package version.
        package_version: u32,
    },
    /// The device list is empty, longer than 32, contains a duplicate, or has
    /// an empty id.
    InvalidDevices(String),
    /// A listed device already has an `in_progress` rollout.
    DeviceBusy(String),
    /// An identical `in_progress` or `paused` rollout already exists.
    Existing(Box<Rollout>),
    /// No rollout has the requested id.
    UnknownRollout(i64),
    /// The rollout's state does not allow the requested change.
    WrongState(RolloutState),
    /// A listed device that is not updated yet sends no heartbeats.
    DeviceOffline(String),
    /// A SQLite operation failed.
    Storage(StorageError),
}

impl fmt::Display for RolloutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownPackage(sha256) => write!(f, "unknown OTA package {sha256}"),
            Self::PackageMismatch {
                kind,
                target,
                version,
                package_kind,
                package_target,
                package_version,
            } => write!(
                f,
                "package {package_kind}/{package_target} v{package_version} does not match requested {kind}/{target} v{version}"
            ),
            Self::InvalidDevices(detail) => write!(f, "invalid rollout devices: {detail}"),
            Self::DeviceBusy(device_id) => {
                write!(f, "device {device_id} already has an in-progress rollout")
            }
            Self::Existing(rollout) => write!(
                f,
                "identical OTA rollout {} already exists ({})",
                rollout.id,
                rollout.state.as_str()
            ),
            Self::UnknownRollout(id) => write!(f, "unknown OTA rollout {id}"),
            Self::WrongState(state) => write!(f, "the rollout is {}", state.as_str()),
            Self::DeviceOffline(device_id) => {
                write!(f, "device {device_id} sends no heartbeats")
            }
            Self::Storage(error) => write!(f, "{error}"),
        }
    }
}

impl Error for RolloutError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Storage(error) => Some(error),
            Self::UnknownPackage(_)
            | Self::PackageMismatch { .. }
            | Self::InvalidDevices(_)
            | Self::DeviceBusy(_)
            | Self::Existing(_)
            | Self::UnknownRollout(_)
            | Self::WrongState(_)
            | Self::DeviceOffline(_) => None,
        }
    }
}

impl From<StorageError> for RolloutError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

/// A durable reading store on a local SQLite file.
///
/// One value owns one connection. The store is not shared across threads;
/// callers that serve concurrent requests keep it behind a mutex or open one
/// store per task.
#[derive(Debug)]
pub struct Storage {
    conn: Connection,
    path: PathBuf,
    /// Row counts of the capped tables, counted once and then kept up to
    /// date, because counting a full table for each insert is slow.
    reading_rows: Option<u64>,
    advisory_rows: Option<u64>,
}

impl Storage {
    /// Opens or creates the store at `path` and applies pending migrations.
    ///
    /// The parent directory must already exist. The connection uses WAL
    /// journaling, `synchronous=FULL`, a 5000 ms busy timeout, and foreign-key
    /// enforcement. Pending migrations run in order, each in one transaction
    /// that also advances `PRAGMA user_version`.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::MissingParent`] when the parent directory does
    /// not exist, [`StorageError::Open`] when SQLite cannot create or open the
    /// file, [`StorageError::UnsupportedSchema`] when `user_version` is newer
    /// than this binary supports, and [`StorageError::Migration`] or
    /// [`StorageError::Sqlite`] when configuring the connection or applying
    /// migrations fails.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
            && !parent.is_dir()
        {
            return Err(StorageError::MissingParent {
                parent: parent.to_path_buf(),
                path,
            });
        }
        let conn = Connection::open(&path).map_err(|source| StorageError::Open {
            path: path.clone(),
            source,
        })?;
        let mut storage = Self {
            conn,
            path,
            reading_rows: None,
            advisory_rows: None,
        };
        let current = storage.schema_version()?;
        let supported = MIGRATIONS.len() as u32;
        if current > supported {
            return Err(StorageError::UnsupportedSchema {
                path: storage.path.clone(),
                found: current,
                supported,
            });
        }
        storage.configure()?;
        storage.apply_migrations(current)?;
        Ok(storage)
    }

    /// Returns the number of stored readings.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Sqlite`] when the count query fails.
    pub fn count(&self) -> Result<u64, StorageError> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM readings", [], |row| row.get(0))
            .map_err(|source| self.sqlite_error(source))?;
        // SQLite returns COUNT(*) as a non-negative integer.
        Ok(count as u64)
    }

    /// Returns the schema version stored in `PRAGMA user_version`.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Sqlite`] when the pragma cannot be read.
    pub fn schema_version(&self) -> Result<u32, StorageError> {
        let version: u32 = self
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(|source| self.sqlite_error(source))?;
        Ok(version)
    }

    /// Stores `reading` with the server-side receive timestamp `received_at_ms`.
    ///
    /// The insert is idempotent on `(node, record)`: a duplicate returns
    /// [`IngestOutcome::Duplicate`] and leaves the original row unchanged.
    /// With `synchronous=FULL` the row is durable when this returns `Ok`.
    /// Delegates to [`Storage::ingest_capped`] with no row cap, so existing
    /// callers keep unbounded readings.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Sqlite`] when the insert fails.
    pub fn ingest(
        &mut self,
        reading: Reading,
        received_at_ms: i64,
    ) -> Result<IngestOutcome, StorageError> {
        self.ingest_capped(reading, received_at_ms, None)
    }

    /// Stores `reading` and optionally evicts the oldest readings beyond a cap.
    ///
    /// The insert is idempotent on `(node, record)`: a duplicate returns
    /// [`IngestOutcome::Duplicate`] and leaves the original row unchanged,
    /// evicting nothing even when the table already holds more than
    /// `max_rows`. When the insert is new and `max_rows` is `Some(n)`, the
    /// oldest rows by `id` are deleted until `COUNT(*) <= n`. The insert and
    /// eviction run in one `BEGIN IMMEDIATE` transaction, so a failed
    /// eviction rolls the insert back.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Sqlite`] when the transaction or a statement
    /// fails.
    pub fn ingest_capped(
        &mut self,
        reading: Reading,
        received_at_ms: i64,
        max_rows: Option<u64>,
    ) -> Result<IngestOutcome, StorageError> {
        let path = self.path.clone();
        let sqlite = |source: rusqlite::Error| StorageError::Sqlite {
            path: path.clone(),
            source,
        };
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(&sqlite)?;
        let changed = tx
            .execute(
                "INSERT INTO readings (node_id, record_id, temperature_centi_c, received_at_ms)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (node_id, record_id) DO NOTHING",
                params![
                    reading.node.0,
                    reading.record.0,
                    reading.temperature_centi_c,
                    received_at_ms,
                ],
            )
            .map_err(&sqlite)?;
        let outcome = if changed == 0 {
            IngestOutcome::Duplicate
        } else {
            IngestOutcome::Inserted
        };
        let mut rows = self.reading_rows;
        if outcome == IngestOutcome::Inserted {
            rows = after_insert(&tx, "readings", rows, max_rows).map_err(&sqlite)?;
        }
        tx.commit().map_err(&sqlite)?;
        self.reading_rows = rows;
        Ok(outcome)
    }

    /// Returns the most recent `limit` readings in ascending insertion order.
    ///
    /// The result is the tail of the insertion order: with five stored rows,
    /// `recent(2)` returns rows four and five, oldest first. A `limit` larger
    /// than the row count returns every row.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Sqlite`] when the query fails or a stored row
    /// cannot be decoded as a [`Reading`].
    pub fn recent(&self, limit: usize) -> Result<Vec<Reading>, StorageError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut statement = self
            .conn
            .prepare(
                "SELECT node_id, record_id, temperature_centi_c
                 FROM readings
                 ORDER BY id DESC
                 LIMIT ?1",
            )
            .map_err(|source| self.sqlite_error(source))?;
        let rows = statement
            .query_map([limit], |row| {
                Ok(Reading {
                    node: NodeId(row.get(0)?),
                    record: RecordId(row.get(1)?),
                    temperature_centi_c: row.get(2)?,
                })
            })
            .map_err(|source| self.sqlite_error(source))?;
        let mut readings = Vec::new();
        for row in rows {
            readings.push(row.map_err(|source| self.sqlite_error(source))?);
        }
        readings.reverse();
        Ok(readings)
    }

    /// Returns the newest stored reading of `node` and when it was received.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Sqlite`] when the query fails.
    pub fn last_reading(&self, node: NodeId) -> Result<Option<(Reading, i64)>, StorageError> {
        self.conn
            .query_row(
                "SELECT record_id, temperature_centi_c, received_at_ms
                 FROM readings
                 WHERE node_id = ?1
                 ORDER BY record_id DESC
                 LIMIT 1",
                [node.0],
                |row| {
                    let reading = Reading {
                        node,
                        record: RecordId(row.get(0)?),
                        temperature_centi_c: row.get(1)?,
                    };
                    Ok((reading, row.get(2)?))
                },
            )
            .optional()
            .map_err(|source| self.sqlite_error(source))
    }

    /// Stores `fault` and returns whether its ID is new.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Sqlite`] when the insert fails.
    pub fn record_fault(&mut self, fault: &Fault) -> Result<bool, StorageError> {
        self.conn
            .execute(
                "INSERT INTO faults (fault_id, kind, node_id, record_id, detected_at_ms, detail)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (fault_id) DO NOTHING",
                params![
                    fault.fault_id,
                    fault.kind.name(),
                    fault.node.0,
                    fault.record.0,
                    fault.detected_at_ms,
                    fault.detail,
                ],
            )
            .map(|changed| changed > 0)
            .map_err(|source| self.sqlite_error(source))
    }

    /// Returns the most recent `limit` faults, oldest first.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Sqlite`] when the query fails or a stored row
    /// cannot be decoded as a [`Fault`].
    pub fn recent_faults(&self, limit: usize) -> Result<Vec<Fault>, StorageError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let read = || {
            let mut statement = self.conn.prepare(
                "SELECT fault_id, kind, node_id, record_id, detected_at_ms, detail
                 FROM faults
                 ORDER BY id DESC
                 LIMIT ?1",
            )?;
            let rows = statement.query_map([limit], |row| {
                let kind = row.get::<_, String>(1)?.parse::<FaultKind>();
                Ok(Fault {
                    fault_id: row.get(0)?,
                    kind: kind.map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(1, Type::Text, error.into())
                    })?,
                    node: NodeId(row.get(2)?),
                    record: RecordId(row.get(3)?),
                    detected_at_ms: row.get(4)?,
                    detail: row.get(5)?,
                })
            })?;
            rows.collect::<Result<Vec<_>, _>>()
        };
        let mut faults = read().map_err(|source| self.sqlite_error(source))?;
        faults.reverse();
        Ok(faults)
    }

    /// Stores `advisory` and returns whether its ID is new.
    ///
    /// Delegates to [`Storage::record_advisory_capped`] with no row cap, so
    /// the table keeps every distinct advisory.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Sqlite`] when the insert fails.
    pub fn record_advisory(&mut self, advisory: &AdvisoryRecord) -> Result<bool, StorageError> {
        self.record_advisory_capped(advisory, None)
    }

    /// Stores `advisory` and optionally evicts the oldest advisories beyond a
    /// cap.
    ///
    /// The insert is idempotent on `advisory_id` (`ON CONFLICT DO NOTHING`):
    /// a duplicate returns `false` and leaves the original row unchanged,
    /// evicting nothing even when the table already holds more than
    /// `max_rows`. When the insert is new and `max_rows` is `Some(n)`, the
    /// oldest rows by `id` are deleted until `COUNT(*) <= n`. The insert and
    /// eviction run in one `BEGIN IMMEDIATE` transaction, so a failed
    /// eviction rolls the insert back.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Sqlite`] when the transaction or a statement
    /// fails.
    pub fn record_advisory_capped(
        &mut self,
        advisory: &AdvisoryRecord,
        max_rows: Option<u64>,
    ) -> Result<bool, StorageError> {
        let path = self.path.clone();
        let sqlite = |source: rusqlite::Error| StorageError::Sqlite {
            path: path.clone(),
            source,
        };
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(&sqlite)?;
        let score = i64::try_from(advisory.score_milli_sigma)
            .map_err(|error| sqlite(rusqlite::Error::ToSqlConversionFailure(Box::new(error))))?;
        let changed = tx
            .execute(
                "INSERT INTO advisories
                     (advisory_id, model_id, model_version, model_sha256, node_id,
                      record_id, detected_at_ms, score_milli_sigma, confidence,
                      routing, detail)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                 ON CONFLICT (advisory_id) DO NOTHING",
                params![
                    advisory.advisory_id,
                    advisory.model_id,
                    advisory.model_version,
                    advisory.model_sha256,
                    advisory.node.0,
                    advisory.record.0,
                    advisory.detected_at_ms,
                    score,
                    advisory.confidence.as_str(),
                    advisory.routing.as_str(),
                    advisory.detail,
                ],
            )
            .map_err(&sqlite)?;
        let new = changed > 0;
        let mut rows = self.advisory_rows;
        if new {
            rows = after_insert(&tx, "advisories", rows, max_rows).map_err(&sqlite)?;
        }
        tx.commit().map_err(&sqlite)?;
        self.advisory_rows = rows;
        Ok(new)
    }

    /// Returns the most recent `limit` advisories, oldest first.
    ///
    /// The result is the tail of the insertion order, matching the
    /// `GET /advisories` order: with five stored rows, `recent_advisories(2)`
    /// returns rows four and five. A `limit` larger than the row count returns
    /// every row.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Sqlite`] when the query fails or a stored row
    /// cannot be decoded as an [`AdvisoryRecord`].
    pub fn recent_advisories(&self, limit: usize) -> Result<Vec<AdvisoryRecord>, StorageError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let read = || {
            let mut statement = self.conn.prepare(
                "SELECT advisory_id, model_id, model_version, model_sha256, node_id,
                        record_id, detected_at_ms, score_milli_sigma, confidence,
                        routing, detail
                 FROM advisories
                 ORDER BY id DESC
                 LIMIT ?1",
            )?;
            let rows = statement.query_map([limit], |row| {
                let score: i64 = row.get(7)?;
                let score = u64::try_from(score).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(7, Type::Integer, Box::new(error))
                })?;
                Ok(AdvisoryRecord {
                    advisory_id: row.get(0)?,
                    model_id: row.get(1)?,
                    model_version: row.get(2)?,
                    model_sha256: row.get(3)?,
                    node: NodeId(row.get(4)?),
                    record: RecordId(row.get(5)?),
                    detected_at_ms: row.get(6)?,
                    score_milli_sigma: score,
                    confidence: parse_column(row.get::<_, String>(8)?, 8)?,
                    routing: parse_column(row.get::<_, String>(9)?, 9)?,
                    detail: row.get(10)?,
                })
            })?;
            rows.collect::<Result<Vec<_>, _>>()
        };
        let mut advisories = read().map_err(|source| self.sqlite_error(source))?;
        advisories.reverse();
        Ok(advisories)
    }

    /// Returns the number of stored advisories.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Sqlite`] when the count query fails.
    pub fn count_advisories(&self) -> Result<u64, StorageError> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM advisories", [], |row| row.get(0))
            .map_err(|source| self.sqlite_error(source))?;
        // SQLite returns COUNT(*) as a non-negative integer.
        Ok(count as u64)
    }

    /// Atomically requests a desired configuration for `node`.
    ///
    /// The whole check-and-write runs in one `BEGIN IMMEDIATE` transaction:
    /// the request is accepted only when `base_revision` (when `Some`) equals
    /// the current desired revision (0 when absent) **and** `revision` is
    /// greater than `max(current desired revision, current applied
    /// revision)`. On acceptance the desired config is upserted and committed.
    /// On rejection nothing is written and the result carries the current
    /// desired/applied snapshot plus the reject reason.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Sqlite`] when the transaction or a statement
    /// fails.
    pub fn request_desired(
        &mut self,
        node: NodeId,
        base_revision: Option<u32>,
        revision: u32,
        interval_ms: u32,
        now_ms: i64,
    ) -> Result<DesiredResult, StorageError> {
        let path = self.path.clone();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|source| StorageError::Sqlite {
                path: path.clone(),
                source,
            })?;
        let desired = tx
            .query_row(
                "SELECT node_id, revision, interval_ms, requested_at_ms
                 FROM desired_configs
                 WHERE node_id = ?1",
                [node.0],
                |row| {
                    Ok(DesiredConfig {
                        node: NodeId(row.get(0)?),
                        revision: row.get(1)?,
                        interval_ms: row.get(2)?,
                        requested_at_ms: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(|source| StorageError::Sqlite {
                path: path.clone(),
                source,
            })?;
        let applied = tx
            .query_row(
                "SELECT node_id, revision, interval_ms, applied_at_ms
                 FROM applied_configs
                 WHERE node_id = ?1",
                [node.0],
                |row| {
                    Ok(AppliedConfig {
                        node: NodeId(row.get(0)?),
                        revision: row.get(1)?,
                        interval_ms: row.get(2)?,
                        applied_at_ms: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(|source| StorageError::Sqlite {
                path: path.clone(),
                source,
            })?;
        let desired_rev = desired.as_ref().map(|c| c.revision).unwrap_or(0);
        let applied_rev = applied.as_ref().map(|c| c.revision).unwrap_or(0);
        let max_current = desired_rev.max(applied_rev);

        if base_revision.is_some_and(|base| base != desired_rev) {
            tx.rollback().map_err(|source| StorageError::Sqlite {
                path: path.clone(),
                source,
            })?;
            return Ok(DesiredResult::Rejected {
                reason: RejectReason::BaseMismatch,
                desired,
                applied,
            });
        }
        if revision <= max_current {
            tx.rollback().map_err(|source| StorageError::Sqlite {
                path: path.clone(),
                source,
            })?;
            return Ok(DesiredResult::Rejected {
                reason: RejectReason::RevisionNotNewer,
                desired,
                applied,
            });
        }

        tx.execute(
            "INSERT INTO desired_configs (node_id, revision, interval_ms, requested_at_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (node_id) DO UPDATE SET
                 revision = excluded.revision,
                 interval_ms = excluded.interval_ms,
                 requested_at_ms = excluded.requested_at_ms",
            params![node.0, revision, interval_ms, now_ms],
        )
        .map_err(|source| StorageError::Sqlite {
            path: path.clone(),
            source,
        })?;
        tx.commit().map_err(|source| StorageError::Sqlite {
            path: path.clone(),
            source,
        })?;
        Ok(DesiredResult::Accepted {
            desired: DesiredConfig {
                node,
                revision,
                interval_ms,
                requested_at_ms: now_ms,
            },
            applied,
        })
    }

    /// Upserts the applied configuration for `node` only when `revision` is
    /// newer than the stored applied revision, or when no row exists yet.
    ///
    /// Returns `true` when the applied config was inserted or updated, `false`
    /// when `revision` is equal to or older than the stored one (a duplicate
    /// no-op).
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Sqlite`] when the transaction or a statement
    /// fails.
    pub fn record_applied(
        &mut self,
        node: NodeId,
        revision: u32,
        interval_ms: u32,
        now_ms: i64,
    ) -> Result<bool, StorageError> {
        let path = self.path.clone();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|source| StorageError::Sqlite {
                path: path.clone(),
                source,
            })?;
        let current: Option<u32> = tx
            .query_row(
                "SELECT revision FROM applied_configs WHERE node_id = ?1",
                [node.0],
                |row| row.get(0),
            )
            .optional()
            .map_err(|source| StorageError::Sqlite {
                path: path.clone(),
                source,
            })?;
        if let Some(previous) = current
            && revision <= previous
        {
            tx.rollback().map_err(|source| StorageError::Sqlite {
                path: path.clone(),
                source,
            })?;
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO applied_configs (node_id, revision, interval_ms, applied_at_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (node_id) DO UPDATE SET
                 revision = excluded.revision,
                 interval_ms = excluded.interval_ms,
                 applied_at_ms = excluded.applied_at_ms",
            params![node.0, revision, interval_ms, now_ms],
        )
        .map_err(|source| StorageError::Sqlite {
            path: path.clone(),
            source,
        })?;
        tx.commit().map_err(|source| StorageError::Sqlite {
            path: path.clone(),
            source,
        })?;
        Ok(true)
    }

    /// Returns all desired configs, ordered by node id. Loads at
    /// fleet-server startup alongside [`Storage::open`].
    pub fn desired_configs(&self) -> Result<Vec<DesiredConfig>, StorageError> {
        let mut statement = self
            .conn
            .prepare(
                "SELECT node_id, revision, interval_ms, requested_at_ms
                 FROM desired_configs
                 ORDER BY node_id",
            )
            .map_err(|source| self.sqlite_error(source))?;
        let rows = statement
            .query_map([], |row| {
                Ok(DesiredConfig {
                    node: NodeId(row.get(0)?),
                    revision: row.get(1)?,
                    interval_ms: row.get(2)?,
                    requested_at_ms: row.get(3)?,
                })
            })
            .map_err(|source| self.sqlite_error(source))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|source| self.sqlite_error(source))
    }

    /// Returns all applied configs, ordered by node id. Loads at
    /// fleet-server startup alongside [`Storage::open`].
    pub fn applied_configs(&self) -> Result<Vec<AppliedConfig>, StorageError> {
        let mut statement = self
            .conn
            .prepare(
                "SELECT node_id, revision, interval_ms, applied_at_ms
                 FROM applied_configs
                 ORDER BY node_id",
            )
            .map_err(|source| self.sqlite_error(source))?;
        let rows = statement
            .query_map([], |row| {
                Ok(AppliedConfig {
                    node: NodeId(row.get(0)?),
                    revision: row.get(1)?,
                    interval_ms: row.get(2)?,
                    applied_at_ms: row.get(3)?,
                })
            })
            .map_err(|source| self.sqlite_error(source))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|source| self.sqlite_error(source))
    }

    /// Returns the desired config for `node`, if any.
    pub fn desired_config(&self, node: NodeId) -> Result<Option<DesiredConfig>, StorageError> {
        self.conn
            .query_row(
                "SELECT node_id, revision, interval_ms, requested_at_ms
                 FROM desired_configs
                 WHERE node_id = ?1",
                [node.0],
                |row| {
                    Ok(DesiredConfig {
                        node: NodeId(row.get(0)?),
                        revision: row.get(1)?,
                        interval_ms: row.get(2)?,
                        requested_at_ms: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(|source| self.sqlite_error(source))
    }

    /// Returns the applied config for `node`, if any.
    pub fn applied_config(&self, node: NodeId) -> Result<Option<AppliedConfig>, StorageError> {
        self.conn
            .query_row(
                "SELECT node_id, revision, interval_ms, applied_at_ms
                 FROM applied_configs
                 WHERE node_id = ?1",
                [node.0],
                |row| {
                    Ok(AppliedConfig {
                        node: NodeId(row.get(0)?),
                        revision: row.get(1)?,
                        interval_ms: row.get(2)?,
                        applied_at_ms: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(|source| self.sqlite_error(source))
    }

    /// Stores an OTA package, returning `true` when it was inserted.
    ///
    /// The insert is idempotent on `sha256`: a duplicate returns `false` and
    /// leaves the original row (metadata and bytes) unchanged. `meta.sha256`
    /// must be 64 characters, `meta.version` positive, and `meta.size` must
    /// equal `bytes.len()`.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::InvalidOta`] when `meta` is inconsistent with
    /// `bytes`, and [`StorageError::Sqlite`] when the transaction or insert
    /// fails.
    pub fn store_ota_package(
        &mut self,
        meta: &OtaPackageMeta,
        bytes: &[u8],
        now_ms: i64,
    ) -> Result<bool, StorageError> {
        let path = self.path.clone();
        let invalid = |detail: String| StorageError::InvalidOta {
            path: path.clone(),
            detail,
        };
        if meta.sha256.len() != 64 {
            return Err(invalid(format!(
                "sha256 must be 64 characters, got {}",
                meta.sha256.len()
            )));
        }
        if meta.version == 0 {
            return Err(invalid("version must be positive".into()));
        }
        if meta.size == 0 || usize::try_from(meta.size).ok() != Some(bytes.len()) {
            return Err(invalid(format!(
                "size {} does not match {} package bytes",
                meta.size,
                bytes.len()
            )));
        }
        let size = i64::try_from(meta.size)
            .map_err(|_| invalid(format!("size {} is too large", meta.size)))?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|source| StorageError::Sqlite {
                path: path.clone(),
                source,
            })?;
        let inserted = tx
            .execute(
                "INSERT INTO ota_packages
                     (sha256, kind, target, version, label, size, manifest_json, package, uploaded_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT (sha256) DO NOTHING",
                params![
                    meta.sha256,
                    meta.kind.as_str(),
                    meta.target,
                    meta.version,
                    meta.label,
                    size,
                    meta.manifest_json,
                    bytes,
                    now_ms,
                ],
            )
            .map_err(|source| StorageError::Sqlite {
                path: path.clone(),
                source,
            })?;
        tx.commit().map_err(|source| StorageError::Sqlite {
            path: path.clone(),
            source,
        })?;
        Ok(inserted > 0)
    }

    /// Returns a stored OTA package (metadata and raw bytes), if present.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Sqlite`] when the query fails or a stored row
    /// cannot be decoded.
    pub fn ota_package(&self, sha256: &str) -> Result<Option<OtaPackage>, StorageError> {
        self.conn
            .query_row(
                "SELECT sha256, kind, target, version, label, size, manifest_json, package
                 FROM ota_packages
                 WHERE sha256 = ?1",
                [sha256],
                |row| {
                    Ok(OtaPackage {
                        meta: package_meta_from_row(row)?,
                        bytes: row.get(7)?,
                    })
                },
            )
            .optional()
            .map_err(|source| self.sqlite_error(source))
    }

    /// Returns a stored OTA package's metadata (without the bytes), if present.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Sqlite`] when the query fails or a stored row
    /// cannot be decoded.
    pub fn ota_package_meta(&self, sha256: &str) -> Result<Option<OtaPackageMeta>, StorageError> {
        self.conn
            .query_row(
                "SELECT sha256, kind, target, version, label, size, manifest_json
                 FROM ota_packages
                 WHERE sha256 = ?1",
                [sha256],
                package_meta_from_row,
            )
            .optional()
            .map_err(|source| self.sqlite_error(source))
    }

    /// Creates an OTA rollout for `sha256` across `devices`.
    ///
    /// Validation order: `devices` must hold 1..=32 unique non-empty ids (the
    /// first is the canary); the package must exist and match
    /// `kind`/`target`/`version`; an identical `in_progress` or `paused`
    /// rollout (same package and ordered device list) returns
    /// [`RolloutError::Existing`] with that rollout; otherwise any listed
    /// device already in an `in_progress` rollout rejects with
    /// [`RolloutError::DeviceBusy`]. On success the rollout is inserted
    /// `in_progress` with every device row `pending` at its list index.
    ///
    /// # Errors
    ///
    /// Returns [`RolloutError`] for validation, busy, existing, and SQLite
    /// failures.
    pub fn create_ota_rollout(
        &mut self,
        kind: OtaKind,
        target: &str,
        version: u32,
        sha256: &str,
        devices: &[String],
        now_ms: i64,
    ) -> Result<Rollout, RolloutError> {
        validate_rollout_devices(devices)?;
        let path = self.path.clone();
        let sqlite = |source: rusqlite::Error| StorageError::Sqlite {
            path: path.clone(),
            source,
        };
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(&sqlite)?;
        let meta = tx
            .query_row(
                "SELECT sha256, kind, target, version, label, size, manifest_json
                 FROM ota_packages
                 WHERE sha256 = ?1",
                [sha256],
                package_meta_from_row,
            )
            .optional()
            .map_err(&sqlite)?;
        let Some(meta) = meta else {
            return Err(RolloutError::UnknownPackage(sha256.to_string()));
        };
        if meta.kind != kind || meta.target != target || meta.version != version {
            return Err(RolloutError::PackageMismatch {
                kind,
                target: target.to_string(),
                version,
                package_kind: meta.kind,
                package_target: meta.target,
                package_version: meta.version,
            });
        }
        if let Some(existing) = find_identical_rollout(&tx, sha256, devices).map_err(&sqlite)? {
            return Err(RolloutError::Existing(Box::new(existing)));
        }
        if let Some(device) = busy_rollout_device(&tx, devices).map_err(&sqlite)? {
            return Err(RolloutError::DeviceBusy(device));
        }
        let Some(canary) = devices.first() else {
            return Err(RolloutError::InvalidDevices(
                "at least one device is required".into(),
            ));
        };
        tx.execute(
            "INSERT INTO ota_rollouts
                 (kind, target, version, sha256, state, canary_device, created_at_ms, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, 'in_progress', ?5, ?6, ?6)",
            params![kind.as_str(), target, version, sha256, canary, now_ms],
        )
        .map_err(&sqlite)?;
        let rollout_id = tx.last_insert_rowid();
        let rows = insert_rollout_devices(&tx, rollout_id, devices, now_ms).map_err(&sqlite)?;
        tx.commit().map_err(&sqlite)?;
        Ok(Rollout {
            id: rollout_id,
            kind,
            target: target.to_string(),
            version,
            sha256: sha256.to_string(),
            state: RolloutState::InProgress,
            canary_device: canary.clone(),
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            devices: rows,
        })
    }

    /// Continues a `paused` rollout where it stopped.
    ///
    /// Devices that failed or rolled back become `pending` again with the
    /// detail `resumed`, and are offered the package once more. A device that
    /// rolled this package back refuses it, which pauses the rollout again;
    /// it needs a new version.
    ///
    /// # Errors
    ///
    /// Returns [`RolloutError::UnknownRollout`], [`RolloutError::WrongState`]
    /// when the rollout is not `paused`, [`RolloutError::DeviceBusy`] when a
    /// device is in another `in_progress` rollout,
    /// [`RolloutError::DeviceOffline`] when a device that is not updated yet
    /// went silent, and [`RolloutError::Storage`] for SQLite failures.
    pub fn resume_ota_rollout(&mut self, id: i64, now_ms: i64) -> Result<Rollout, RolloutError> {
        self.change_rollout(id, &[RolloutState::Paused], |tx, rollout| {
            let devices: Vec<String> = rollout
                .devices
                .iter()
                .map(|device| device.device_id.clone())
                .collect();
            if let Some(device) = busy_rollout_device(tx, &devices)? {
                return Ok(Err(RolloutError::DeviceBusy(device)));
            }
            let offline = tx
                .query_row(
                    "SELECT rd.device_id
                     FROM ota_rollout_devices rd
                     JOIN ota_devices d ON d.device_id = rd.device_id
                     WHERE rd.rollout_id = ?1 AND rd.state <> 'active' AND d.heartbeat_stale = 1
                     ORDER BY rd.position
                     LIMIT 1",
                    [id],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(device) = offline {
                return Ok(Err(RolloutError::DeviceOffline(device)));
            }
            tx.execute(
                "UPDATE ota_rollout_devices
                 SET state = 'pending', detail = ?1, updated_at_ms = ?2
                 WHERE rollout_id = ?3 AND state <> 'active'",
                params![RESUMED_DETAIL, now_ms, id],
            )?;
            set_rollout_state(tx, id, RolloutState::InProgress, now_ms)?;
            Ok(Ok(()))
        })
    }

    /// Ends an `in_progress` or `paused` rollout for good.
    ///
    /// Nothing is offered any more. A device that already has the package may
    /// still finish installing it.
    ///
    /// # Errors
    ///
    /// Returns [`RolloutError::UnknownRollout`], [`RolloutError::WrongState`]
    /// when the rollout already ended, and [`RolloutError::Storage`] for
    /// SQLite failures.
    pub fn cancel_ota_rollout(&mut self, id: i64, now_ms: i64) -> Result<Rollout, RolloutError> {
        let from = [RolloutState::InProgress, RolloutState::Paused];
        self.change_rollout(id, &from, |tx, _| {
            set_rollout_state(tx, id, RolloutState::Cancelled, now_ms).map(Ok)
        })
    }

    /// Runs `change` on a rollout in one of the states in `from` and returns
    /// the rollout as it is afterwards. A refused change leaves no trace.
    fn change_rollout(
        &mut self,
        id: i64,
        from: &[RolloutState],
        change: impl FnOnce(
            &rusqlite::Transaction<'_>,
            &Rollout,
        ) -> rusqlite::Result<Result<(), RolloutError>>,
    ) -> Result<Rollout, RolloutError> {
        let path = self.path.clone();
        let sqlite = |source: rusqlite::Error| StorageError::Sqlite {
            path: path.clone(),
            source,
        };
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(&sqlite)?;
        let Some(rollout) = load_rollout(&tx, id).map_err(&sqlite)? else {
            return Err(RolloutError::UnknownRollout(id));
        };
        if !from.contains(&rollout.state) {
            return Err(RolloutError::WrongState(rollout.state));
        }
        change(&tx, &rollout).map_err(&sqlite)??;
        let changed = load_rollout(&tx, id).map_err(&sqlite)?;
        tx.commit().map_err(&sqlite)?;
        changed.ok_or(RolloutError::UnknownRollout(id))
    }

    /// Records a device heartbeat atomically and returns any update offer.
    ///
    /// One `BEGIN IMMEDIATE` transaction upserts `ota_devices` with
    /// `last_heartbeat_at_ms = now_ms` and `heartbeat_stale = 0`, updates the
    /// device's newest `in_progress` rollout row (`active` at the rollout
    /// version → `active`, or `failed` when the installed package differs;
    /// `activating` → `in_progress`, `rolled_back` → `rolled_back`, `failed` →
    /// `failed`), recomputes the rollout state (any `rolled_back`/`failed` →
    /// `paused`, all `active` → `completed`, else `in_progress`), and offers
    /// the rollout package only when the device is not `activating`, its row is
    /// `pending` or `in_progress` in an `in_progress` rollout,
    /// `installed_version` is below the rollout version, and the device is the
    /// canary or the canary row is `active`; an offer marks the device row
    /// `in_progress`.
    ///
    /// A device that still polls while its row is `in_progress` lost the offer,
    /// for example in a restart, so it is offered again. A `failed`,
    /// `rolled_back`, or `activating` report that names another package than the
    /// rollout's (`attempt_sha256`) leaves the rollout alone.
    ///
    /// `recovered` is `true` when the device was previously marked
    /// `heartbeat_stale`; this heartbeat clears the flag.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::InvalidOta`] when `device_id` is empty and
    /// [`StorageError::Sqlite`] when the transaction or a statement fails.
    pub fn record_ota_heartbeat(
        &mut self,
        report: &HeartbeatReport,
        now_ms: i64,
    ) -> Result<HeartbeatResult, StorageError> {
        let path = self.path.clone();
        if report.device_id.is_empty() {
            return Err(StorageError::InvalidOta {
                path,
                detail: "device id must not be empty".into(),
            });
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|source| StorageError::Sqlite {
                path: path.clone(),
                source,
            })?;
        let was_stale: Option<bool> = tx
            .query_row(
                "SELECT heartbeat_stale FROM ota_devices WHERE device_id = ?1",
                [&report.device_id],
                |row| Ok(row.get::<_, i64>(0)? != 0),
            )
            .optional()
            .map_err(|source| StorageError::Sqlite {
                path: path.clone(),
                source,
            })?;
        tx.execute(
            "INSERT INTO ota_devices
                 (device_id, kind, target, installed_version, installed_sha256, state, detail,
                  last_heartbeat_at_ms, heartbeat_stale, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?8)
             ON CONFLICT (device_id) DO UPDATE SET
                 kind = excluded.kind,
                 target = excluded.target,
                 installed_version = excluded.installed_version,
                 installed_sha256 = excluded.installed_sha256,
                 state = excluded.state,
                 detail = excluded.detail,
                 last_heartbeat_at_ms = excluded.last_heartbeat_at_ms,
                 heartbeat_stale = 0,
                 updated_at_ms = excluded.updated_at_ms",
            params![
                report.device_id,
                report.kind.as_str(),
                report.target,
                report.installed_version,
                report.installed_sha256,
                report.state.as_str(),
                report.detail,
                now_ms,
            ],
        )
        .map_err(|source| StorageError::Sqlite {
            path: path.clone(),
            source,
        })?;
        let rollout_event = apply_device_report_to_rollout(
            &tx,
            &DeviceReport {
                device_id: &report.device_id,
                installed_version: report.installed_version,
                installed_sha256: report.installed_sha256.as_deref(),
                state: report.state,
                detail: &report.detail,
                attempt_sha256: report.attempt_sha256.as_deref(),
            },
            now_ms,
        )
        .map_err(|source| StorageError::Sqlite {
            path: path.clone(),
            source,
        })?;
        let update = if report.state == DeviceState::Activating {
            None
        } else {
            offer_update(&tx, &report.device_id, report.installed_version, now_ms).map_err(
                |source| StorageError::Sqlite {
                    path: path.clone(),
                    source,
                },
            )?
        };
        tx.commit().map_err(|source| StorageError::Sqlite {
            path: path.clone(),
            source,
        })?;
        Ok(HeartbeatResult {
            update,
            recovered: was_stale.unwrap_or(false),
            rollout_event,
        })
    }

    /// Records a phone `delivery_ack` for a package committed by the Pi.
    ///
    /// Upserts `ota_devices` with `installed_version = active_version`,
    /// `installed_sha256 = active_sha256`, and the state implied by `outcome`
    /// (`installed` → `active`, `rolled_back` → `rolled_back`, `failed` →
    /// `failed`), then applies the same rollout-device update and
    /// pause/completion rules as [`Storage::record_ota_heartbeat`], with no
    /// update offer. An existing device row's heartbeat timestamp and stale
    /// flag are left unchanged; a new row starts at `now_ms` and not stale.
    ///
    /// Returns the rollout transition caused by the report, if any.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::InvalidOta`] when `device_id` is empty and
    /// [`StorageError::Sqlite`] when the transaction or a statement fails.
    pub fn record_ota_delivery_ack(
        &mut self,
        ack: &DeliveryAck,
        now_ms: i64,
    ) -> Result<Option<RolloutEvent>, StorageError> {
        let path = self.path.clone();
        if ack.device_id.is_empty() {
            return Err(StorageError::InvalidOta {
                path,
                detail: "device id must not be empty".into(),
            });
        }
        let state = match ack.outcome {
            DeliveryOutcome::Installed => DeviceState::Active,
            DeliveryOutcome::RolledBack => DeviceState::RolledBack,
            DeliveryOutcome::Failed => DeviceState::Failed,
        };
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|source| StorageError::Sqlite {
                path: path.clone(),
                source,
            })?;
        tx.execute(
            "INSERT INTO ota_devices
                 (device_id, kind, target, installed_version, installed_sha256, state, detail,
                  last_heartbeat_at_ms, heartbeat_stale, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?8)
             ON CONFLICT (device_id) DO UPDATE SET
                 kind = excluded.kind,
                 target = excluded.target,
                 installed_version = excluded.installed_version,
                 installed_sha256 = excluded.installed_sha256,
                 state = excluded.state,
                 detail = excluded.detail,
                 updated_at_ms = excluded.updated_at_ms",
            params![
                ack.device_id,
                ack.kind.as_str(),
                ack.target,
                ack.active_version,
                ack.active_sha256,
                state.as_str(),
                ack.detail,
                now_ms,
            ],
        )
        .map_err(|source| StorageError::Sqlite {
            path: path.clone(),
            source,
        })?;
        let event = apply_device_report_to_rollout(
            &tx,
            &DeviceReport {
                device_id: &ack.device_id,
                installed_version: ack.active_version,
                installed_sha256: ack.active_sha256.as_deref(),
                state,
                detail: &ack.detail,
                attempt_sha256: Some(&ack.sha256),
            },
            now_ms,
        )
        .map_err(|source| StorageError::Sqlite {
            path: path.clone(),
            source,
        })?;
        tx.commit().map_err(|source| StorageError::Sqlite {
            path: path.clone(),
            source,
        })?;
        Ok(event)
    }

    /// Marks devices whose heartbeat is older than `timeout_ms` as stale and
    /// pauses any `in_progress` rollout with a stale device.
    ///
    /// A device is newly stale when `heartbeat_stale = 0` and
    /// `now_ms - last_heartbeat_at_ms > timeout_ms`; those ids are marked
    /// stale and returned in device-id order for logging. Every stale device
    /// (newly marked or already marked) with a `pending`/`in_progress` row in
    /// an `in_progress` rollout pauses that rollout, setting the device's
    /// rollout row detail to `heartbeat_stale`.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Sqlite`] when the transaction or a statement
    /// fails.
    pub fn sweep_stale_heartbeats(
        &mut self,
        now_ms: i64,
        timeout_ms: i64,
    ) -> Result<Vec<String>, StorageError> {
        let path = self.path.clone();
        let sqlite = |source: rusqlite::Error| StorageError::Sqlite {
            path: path.clone(),
            source,
        };
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(&sqlite)?;
        let newly_stale = newly_stale_devices(&tx, now_ms, timeout_ms).map_err(&sqlite)?;
        for device_id in &newly_stale {
            tx.execute(
                "UPDATE ota_devices
                 SET heartbeat_stale = 1, updated_at_ms = ?1
                 WHERE device_id = ?2",
                params![now_ms, device_id],
            )
            .map_err(&sqlite)?;
        }
        let stale_rows = stale_rollout_rows(&tx).map_err(&sqlite)?;
        let mut paused_rollouts = BTreeSet::new();
        for (rollout_id, device_id) in &stale_rows {
            tx.execute(
                "UPDATE ota_rollout_devices
                 SET detail = 'heartbeat_stale', updated_at_ms = ?1
                 WHERE rollout_id = ?2 AND device_id = ?3",
                params![now_ms, rollout_id, device_id],
            )
            .map_err(&sqlite)?;
            paused_rollouts.insert(*rollout_id);
        }
        for rollout_id in paused_rollouts {
            tx.execute(
                "UPDATE ota_rollouts
                 SET state = 'paused', updated_at_ms = ?1
                 WHERE id = ?2 AND state = 'in_progress'",
                params![now_ms, rollout_id],
            )
            .map_err(&sqlite)?;
        }
        tx.commit().map_err(&sqlite)?;
        Ok(newly_stale)
    }

    /// Returns a consistent snapshot of OTA packages, devices, and rollouts.
    ///
    /// Devices report `heartbeat = online` when
    /// `now_ms - last_heartbeat_at_ms <= timeout_ms` and `stale` otherwise.
    /// Packages are ordered by upload time then SHA-256, devices by device id,
    /// rollouts by id, and each rollout's devices by position.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Sqlite`] when a query fails or a stored row
    /// cannot be decoded.
    pub fn ota_status(&self, now_ms: i64, timeout_ms: i64) -> Result<OtaStatus, StorageError> {
        let path = self.path.clone();
        let sqlite = |source: rusqlite::Error| StorageError::Sqlite {
            path: path.clone(),
            source,
        };
        let tx = self.conn.unchecked_transaction().map_err(&sqlite)?;
        let status = (|| -> rusqlite::Result<OtaStatus> {
            let packages = {
                let mut statement = tx.prepare(
                    "SELECT sha256, kind, target, version, label, size, manifest_json
                     FROM ota_packages
                     ORDER BY uploaded_at_ms, sha256",
                )?;
                let rows = statement.query_map([], package_meta_from_row)?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            let devices = {
                let mut statement = tx.prepare(
                    "SELECT device_id, kind, target, installed_version, installed_sha256,
                            state, detail, last_heartbeat_at_ms
                     FROM ota_devices
                     ORDER BY device_id",
                )?;
                let rows = statement.query_map([], |row| {
                    let last_heartbeat_at_ms: i64 = row.get(7)?;
                    let heartbeat = if now_ms.saturating_sub(last_heartbeat_at_ms) <= timeout_ms {
                        HeartbeatHealth::Online
                    } else {
                        HeartbeatHealth::Stale
                    };
                    Ok(OtaDeviceStatus {
                        device_id: row.get(0)?,
                        kind: parse_column(row.get::<_, String>(1)?, 1)?,
                        target: row.get(2)?,
                        installed_version: row.get(3)?,
                        installed_sha256: row.get(4)?,
                        state: parse_column(row.get::<_, String>(5)?, 5)?,
                        detail: row.get(6)?,
                        last_heartbeat_at_ms,
                        heartbeat,
                    })
                })?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            let rollouts = {
                let mut statement = tx.prepare(
                    "SELECT id, kind, target, version, sha256, state, canary_device,
                            created_at_ms, updated_at_ms
                     FROM ota_rollouts
                     ORDER BY id",
                )?;
                let mut rollouts = statement
                    .query_map([], decode_rollout)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                drop(statement);
                for rollout in &mut rollouts {
                    rollout.devices = load_rollout_devices(&tx, rollout.id)?;
                }
                rollouts
            };
            Ok(OtaStatus {
                packages,
                devices,
                rollouts,
            })
        })()
        .map_err(&sqlite)?;
        tx.commit().map_err(&sqlite)?;
        Ok(status)
    }

    fn configure(&self) -> Result<(), StorageError> {
        self.conn
            .busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))
            .map_err(|source| self.sqlite_error(source))?;
        self.conn
            .pragma_update(None, "journal_mode", "WAL")
            .map_err(|source| self.sqlite_error(source))?;
        self.conn
            .pragma_update(None, "synchronous", "FULL")
            .map_err(|source| self.sqlite_error(source))?;
        self.conn
            .pragma_update(None, "foreign_keys", "ON")
            .map_err(|source| self.sqlite_error(source))?;
        Ok(())
    }

    fn apply_migrations(&mut self, applied: u32) -> Result<(), StorageError> {
        let path = self.path.clone();
        for (index, &(name, sql)) in MIGRATIONS.iter().enumerate().skip(applied as usize) {
            let version = (index + 1) as u32;
            let tx = self
                .conn
                .transaction()
                .map_err(|source| migration_error(&path, name, source))?;
            tx.execute_batch(sql)
                .map_err(|source| migration_error(&path, name, source))?;
            tx.pragma_update(None, "user_version", version)
                .map_err(|source| migration_error(&path, name, source))?;
            tx.commit()
                .map_err(|source| migration_error(&path, name, source))?;
        }
        Ok(())
    }

    fn sqlite_error(&self, source: rusqlite::Error) -> StorageError {
        StorageError::Sqlite {
            path: self.path.clone(),
            source,
        }
    }
}

fn migration_error(path: &Path, migration: &'static str, source: rusqlite::Error) -> StorageError {
    StorageError::Migration {
        path: path.to_path_buf(),
        migration,
        source,
    }
}

/// Maximum number of devices in one rollout.
const MAX_ROLLOUT_DEVICES: usize = 32;

/// Decodes a text column into an enum that parses from its SQLite string.
fn parse_column<T>(value: String, column: usize) -> rusqlite::Result<T>
where
    T: FromStr<Err = String>,
{
    value.parse::<T>().map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(column, Type::Text, error.into())
    })
}

/// Accounts for one new row in `table` and, with a cap, deletes the oldest rows
/// (ordered by `id`) until at most `max_rows` remain.
///
/// `rows` is the row count before the insert, if known. Returns the count now;
/// it stays unknown until a cap needs it.
///
/// `table` is always one of this module's internal table names (`readings` or
/// `advisories`); it is never caller input, so formatting it into the
/// statement cannot inject SQL.
fn after_insert(
    conn: &Connection,
    table: &str,
    rows: Option<u64>,
    max_rows: Option<u64>,
) -> rusqlite::Result<Option<u64>> {
    let rows = rows.map(|rows| rows + 1);
    let Some(max_rows) = max_rows else {
        return Ok(rows);
    };
    let count = match rows {
        Some(rows) => rows,
        None => conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            // SQLite returns COUNT(*) as a non-negative integer.
            row.get::<_, i64>(0).map(|count| count as u64)
        })?,
    };
    let excess = count.saturating_sub(max_rows);
    if excess == 0 {
        return Ok(Some(count));
    }
    let deleted = conn.execute(
        &format!(
            "DELETE FROM {table}
             WHERE id IN (SELECT id FROM {table} ORDER BY id ASC LIMIT ?1)"
        ),
        [i64::try_from(excess).unwrap_or(i64::MAX)],
    )?;
    Ok(Some(count - deleted as u64))
}

/// Decodes the metadata columns shared by package queries (columns 0..=6).
fn package_meta_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<OtaPackageMeta> {
    let size: i64 = row.get(5)?;
    let size = u64::try_from(size).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(5, Type::Integer, Box::new(error))
    })?;
    Ok(OtaPackageMeta {
        sha256: row.get(0)?,
        kind: parse_column(row.get::<_, String>(1)?, 1)?,
        target: row.get(2)?,
        version: row.get(3)?,
        label: row.get(4)?,
        size,
        manifest_json: row.get(6)?,
    })
}

/// Decodes rollout columns 0..=8; `devices` is left empty for the caller.
fn decode_rollout(row: &rusqlite::Row<'_>) -> rusqlite::Result<Rollout> {
    Ok(Rollout {
        id: row.get(0)?,
        kind: parse_column(row.get::<_, String>(1)?, 1)?,
        target: row.get(2)?,
        version: row.get(3)?,
        sha256: row.get(4)?,
        state: parse_column(row.get::<_, String>(5)?, 5)?,
        canary_device: row.get(6)?,
        created_at_ms: row.get(7)?,
        updated_at_ms: row.get(8)?,
        devices: Vec::new(),
    })
}

fn load_rollout(conn: &Connection, id: i64) -> rusqlite::Result<Option<Rollout>> {
    let rollout = conn
        .query_row(
            "SELECT id, kind, target, version, sha256, state, canary_device,
                    created_at_ms, updated_at_ms
             FROM ota_rollouts
             WHERE id = ?1",
            [id],
            decode_rollout,
        )
        .optional()?;
    rollout
        .map(|mut rollout| {
            rollout.devices = load_rollout_devices(conn, id)?;
            Ok(rollout)
        })
        .transpose()
}

fn set_rollout_state(
    conn: &Connection,
    id: i64,
    state: RolloutState,
    now_ms: i64,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE ota_rollouts SET state = ?1, updated_at_ms = ?2 WHERE id = ?3",
        params![state.as_str(), now_ms, id],
    )?;
    Ok(())
}

fn load_rollout_devices(
    conn: &Connection,
    rollout_id: i64,
) -> rusqlite::Result<Vec<RolloutDevice>> {
    let mut statement = conn.prepare(
        "SELECT device_id, position, state, detail, updated_at_ms
         FROM ota_rollout_devices
         WHERE rollout_id = ?1
         ORDER BY position, device_id",
    )?;
    let rows = statement.query_map([rollout_id], |row| {
        Ok(RolloutDevice {
            device_id: row.get(0)?,
            position: row.get(1)?,
            state: parse_column(row.get::<_, String>(2)?, 2)?,
            detail: row.get(3)?,
            updated_at_ms: row.get(4)?,
        })
    })?;
    rows.collect()
}

fn load_rollout_device_states(
    conn: &Connection,
    rollout_id: i64,
) -> rusqlite::Result<Vec<RolloutDeviceState>> {
    let mut statement = conn.prepare(
        "SELECT state
         FROM ota_rollout_devices
         WHERE rollout_id = ?1
         ORDER BY position, device_id",
    )?;
    let rows = statement.query_map([rollout_id], |row| {
        parse_column(row.get::<_, String>(0)?, 0)
    })?;
    rows.collect()
}

fn validate_rollout_devices(devices: &[String]) -> Result<(), RolloutError> {
    if devices.is_empty() {
        return Err(RolloutError::InvalidDevices(
            "at least one device is required".into(),
        ));
    }
    if devices.len() > MAX_ROLLOUT_DEVICES {
        return Err(RolloutError::InvalidDevices(format!(
            "at most {MAX_ROLLOUT_DEVICES} devices are allowed, got {}",
            devices.len()
        )));
    }
    let mut seen = BTreeSet::new();
    for device in devices {
        if device.is_empty() {
            return Err(RolloutError::InvalidDevices(
                "device id must not be empty".into(),
            ));
        }
        if !seen.insert(device.as_str()) {
            return Err(RolloutError::InvalidDevices(format!(
                "duplicate device id {device:?}"
            )));
        }
    }
    Ok(())
}

/// Returns the first listed device that already has an `in_progress` rollout.
fn busy_rollout_device(conn: &Connection, devices: &[String]) -> rusqlite::Result<Option<String>> {
    for device in devices {
        let busy: Option<i64> = conn
            .query_row(
                "SELECT r.id
                 FROM ota_rollouts r
                 JOIN ota_rollout_devices rd ON rd.rollout_id = r.id
                 WHERE rd.device_id = ?1 AND r.state = 'in_progress'
                 LIMIT 1",
                [device],
                |row| row.get(0),
            )
            .optional()?;
        if busy.is_some() {
            return Ok(Some(device.clone()));
        }
    }
    Ok(None)
}

/// Inserts `pending` rollout device rows at their list positions.
fn insert_rollout_devices(
    tx: &rusqlite::Transaction<'_>,
    rollout_id: i64,
    devices: &[String],
    now_ms: i64,
) -> rusqlite::Result<Vec<RolloutDevice>> {
    let mut rows = Vec::with_capacity(devices.len());
    for (index, device) in devices.iter().enumerate() {
        // The device list was validated to hold at most 32 entries.
        let position = index as u32;
        tx.execute(
            "INSERT INTO ota_rollout_devices
                 (rollout_id, device_id, position, state, detail, updated_at_ms)
             VALUES (?1, ?2, ?3, 'pending', '', ?4)",
            params![rollout_id, device, position, now_ms],
        )?;
        rows.push(RolloutDevice {
            device_id: device.clone(),
            position,
            state: RolloutDeviceState::Pending,
            detail: String::new(),
            updated_at_ms: now_ms,
        });
    }
    Ok(rows)
}

/// Device ids with `heartbeat_stale = 0` whose heartbeat is older than
/// `timeout_ms`, in device-id order.
fn newly_stale_devices(
    conn: &Connection,
    now_ms: i64,
    timeout_ms: i64,
) -> rusqlite::Result<Vec<String>> {
    let mut statement = conn.prepare(
        "SELECT device_id
         FROM ota_devices
         WHERE heartbeat_stale = 0 AND ?1 - last_heartbeat_at_ms > ?2
         ORDER BY device_id",
    )?;
    let rows = statement.query_map(params![now_ms, timeout_ms], |row| row.get(0))?;
    rows.collect()
}

/// `(rollout_id, device_id)` rows where a stale device has a
/// `pending`/`in_progress` row in an `in_progress` rollout.
fn stale_rollout_rows(conn: &Connection) -> rusqlite::Result<Vec<(i64, String)>> {
    let mut statement = conn.prepare(
        "SELECT r.id, rd.device_id
         FROM ota_rollouts r
         JOIN ota_rollout_devices rd ON rd.rollout_id = r.id
         JOIN ota_devices d ON d.device_id = rd.device_id
         WHERE r.state = 'in_progress'
           AND d.heartbeat_stale = 1
           AND rd.state IN ('pending','in_progress')
         ORDER BY r.id, rd.position, rd.device_id",
    )?;
    let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    rows.collect()
}

/// Returns the newest `in_progress` or `paused` rollout with the same package
/// and ordered device list as a new request.
fn find_identical_rollout(
    conn: &Connection,
    sha256: &str,
    devices: &[String],
) -> rusqlite::Result<Option<Rollout>> {
    let mut statement = conn.prepare(
        "SELECT id, kind, target, version, sha256, state, canary_device,
                created_at_ms, updated_at_ms
         FROM ota_rollouts
         WHERE sha256 = ?1 AND state IN ('in_progress','paused')
         ORDER BY id DESC",
    )?;
    let candidates = statement
        .query_map([sha256], decode_rollout)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    for mut rollout in candidates {
        rollout.devices = load_rollout_devices(conn, rollout.id)?;
        let matches = rollout.devices.len() == devices.len()
            && rollout
                .devices
                .iter()
                .zip(devices)
                .all(|(row, device)| row.device_id.as_str() == device.as_str());
        if matches {
            return Ok(Some(rollout));
        }
    }
    Ok(None)
}

/// The newest `in_progress` rollout listing a device.
struct ActiveRolloutRow {
    rollout_id: i64,
    version: u32,
    sha256: String,
    /// The rollout was resumed and has not offered the device the package since.
    resumed: bool,
}

/// The part of a heartbeat or delivery ack that can move a rollout.
struct DeviceReport<'a> {
    device_id: &'a str,
    installed_version: u32,
    installed_sha256: Option<&'a str>,
    state: DeviceState,
    detail: &'a str,
    attempt_sha256: Option<&'a str>,
}

/// Detail of a rollout row that waits for its first offer after a resume.
const RESUMED_DETAIL: &str = "resumed";

/// Rollout row detail for a device that has another package installed under the
/// rollout's version.
const VERSION_CONFLICT_DETAIL: &str = "version_conflict";

/// The rollout row state and detail a report leads to; `None` leaves it as is.
fn rollout_row_update<'a>(
    active: &ActiveRolloutRow,
    report: &DeviceReport<'a>,
) -> Option<(RolloutDeviceState, &'a str)> {
    // An old failure is reported again after a restart: it says nothing about
    // the package this rollout delivers.
    let other_attempt = report
        .attempt_sha256
        .is_some_and(|sha256| sha256 != active.sha256);
    match report.state {
        DeviceState::Active if report.installed_version == active.version => {
            let conflict = report
                .installed_sha256
                .is_some_and(|sha256| sha256 != active.sha256);
            Some(if conflict {
                (RolloutDeviceState::Failed, VERSION_CONFLICT_DETAIL)
            } else {
                (RolloutDeviceState::Active, report.detail)
            })
        }
        DeviceState::Active | DeviceState::Idle => None,
        // This failure is the one that paused the rollout.
        DeviceState::RolledBack | DeviceState::Failed if active.resumed => None,
        DeviceState::Activating | DeviceState::RolledBack | DeviceState::Failed
            if other_attempt =>
        {
            None
        }
        DeviceState::Activating => Some((RolloutDeviceState::InProgress, report.detail)),
        DeviceState::RolledBack => Some((RolloutDeviceState::RolledBack, report.detail)),
        DeviceState::Failed => Some((RolloutDeviceState::Failed, report.detail)),
    }
}

fn newest_active_rollout_row(
    conn: &Connection,
    device_id: &str,
) -> rusqlite::Result<Option<ActiveRolloutRow>> {
    conn.query_row(
        "SELECT r.id, r.version, r.sha256, rd.state = 'pending' AND rd.detail = ?2
         FROM ota_rollouts r
         JOIN ota_rollout_devices rd ON rd.rollout_id = r.id
         WHERE rd.device_id = ?1 AND r.state = 'in_progress'
         ORDER BY r.id DESC
         LIMIT 1",
        [device_id, RESUMED_DETAIL],
        |row| {
            Ok(ActiveRolloutRow {
                rollout_id: row.get(0)?,
                version: row.get(1)?,
                sha256: row.get(2)?,
                resumed: row.get(3)?,
            })
        },
    )
    .optional()
}

/// Updates the device's row in its newest `in_progress` rollout, recomputes
/// the rollout state, and returns the rollout transition, if any.
fn apply_device_report_to_rollout(
    tx: &rusqlite::Transaction<'_>,
    report: &DeviceReport<'_>,
    now_ms: i64,
) -> rusqlite::Result<Option<RolloutEvent>> {
    let device_id = report.device_id;
    let Some(active) = newest_active_rollout_row(tx, device_id)? else {
        return Ok(None);
    };
    let Some((row_state, detail)) = rollout_row_update(&active, report) else {
        return Ok(None);
    };
    tx.execute(
        "UPDATE ota_rollout_devices
         SET state = ?1, detail = ?2, updated_at_ms = ?3
         WHERE rollout_id = ?4 AND device_id = ?5",
        params![
            row_state.as_str(),
            detail,
            now_ms,
            active.rollout_id,
            device_id
        ],
    )?;
    let states = load_rollout_device_states(tx, active.rollout_id)?;
    let new_state = if states.iter().any(|state| {
        matches!(
            state,
            RolloutDeviceState::RolledBack | RolloutDeviceState::Failed
        )
    }) {
        RolloutState::Paused
    } else if states
        .iter()
        .all(|state| matches!(state, RolloutDeviceState::Active))
    {
        RolloutState::Completed
    } else {
        RolloutState::InProgress
    };
    if new_state == RolloutState::InProgress {
        return Ok(None);
    }
    set_rollout_state(tx, active.rollout_id, new_state, now_ms)?;
    Ok(Some(match new_state {
        RolloutState::Paused => RolloutEvent::Paused {
            rollout_id: active.rollout_id,
            version: active.version,
            device_id: device_id.to_string(),
            reason: if row_state == RolloutDeviceState::RolledBack {
                PauseReason::RolledBack
            } else {
                PauseReason::Failed
            },
        },
        RolloutState::Completed => RolloutEvent::Completed {
            rollout_id: active.rollout_id,
            version: active.version,
        },
        RolloutState::InProgress | RolloutState::Cancelled => return Ok(None),
    }))
}

/// Returns the update offer for `device_id` when the canary gate allows it,
/// marking its rollout row `in_progress` on offer. A row that already is
/// `in_progress` is offered again: the device is polling, not updating.
fn offer_update(
    tx: &rusqlite::Transaction<'_>,
    device_id: &str,
    installed_version: u32,
    now_ms: i64,
) -> rusqlite::Result<Option<OtaUpdateOffer>> {
    let candidate: Option<(i64, u32, String, String)> = tx
        .query_row(
            "SELECT r.id, r.version, r.sha256, r.canary_device
             FROM ota_rollouts r
             JOIN ota_rollout_devices rd ON rd.rollout_id = r.id
             WHERE rd.device_id = ?1 AND rd.state IN ('pending','in_progress')
               AND r.state = 'in_progress'
             ORDER BY r.id DESC
             LIMIT 1",
            [device_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let Some((rollout_id, version, sha256, canary_device)) = candidate else {
        return Ok(None);
    };
    if installed_version >= version {
        return Ok(None);
    }
    if canary_device != device_id {
        let canary_state: Option<RolloutDeviceState> = tx
            .query_row(
                "SELECT state FROM ota_rollout_devices WHERE rollout_id = ?1 AND device_id = ?2",
                params![rollout_id, canary_device],
                |row| parse_column(row.get::<_, String>(0)?, 0),
            )
            .optional()?;
        if canary_state != Some(RolloutDeviceState::Active) {
            return Ok(None);
        }
    }
    let meta = tx
        .query_row(
            "SELECT sha256, kind, target, version, label, size, manifest_json
             FROM ota_packages
             WHERE sha256 = ?1",
            [&sha256],
            package_meta_from_row,
        )
        .optional()?;
    let Some(meta) = meta else {
        return Ok(None);
    };
    tx.execute(
        "UPDATE ota_rollout_devices
         SET state = 'in_progress', updated_at_ms = ?1
         WHERE rollout_id = ?2 AND device_id = ?3",
        params![now_ms, rollout_id, device_id],
    )?;
    Ok(Some(OtaUpdateOffer::from(&meta)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn reading(node: u8, record: u8, temperature_centi_c: i16) -> Reading {
        Reading {
            node: NodeId([node; 16]),
            record: RecordId([record; 16]),
            temperature_centi_c,
        }
    }

    fn store_path(dir: &TempDir) -> PathBuf {
        dir.path().join("fleet.db")
    }

    #[test]
    fn open_creates_file_and_applies_migration() {
        let dir = TempDir::new().expect("create temp dir");
        let path = store_path(&dir);
        assert!(!path.exists());

        let storage = Storage::open(&path).expect("open fresh store");

        assert!(path.exists());
        assert_eq!(storage.schema_version().expect("schema version"), 6);
        assert_eq!(storage.count().expect("count"), 0);
        assert!(storage.recent(10).expect("recent").is_empty());
        let index_count: i64 = storage
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'index' AND name = 'readings_received_at'",
                [],
                |row| row.get(0),
            )
            .expect("index lookup");
        assert_eq!(index_count, 1);
    }

    #[test]
    fn reopen_is_idempotent_and_keeps_data() {
        let dir = TempDir::new().expect("create temp dir");
        let path = store_path(&dir);
        let stored = reading(1, 1, 2150);

        {
            let mut storage = Storage::open(&path).expect("open fresh store");
            assert_eq!(
                storage.ingest(stored, 1_000).expect("first ingest"),
                IngestOutcome::Inserted
            );
            assert_eq!(storage.schema_version().expect("schema version"), 6);
        }

        let mut reopened = Storage::open(&path).expect("reopen store");
        assert_eq!(reopened.schema_version().expect("schema version"), 6);
        assert_eq!(reopened.count().expect("count"), 1);
        assert_eq!(reopened.recent(10).expect("recent"), vec![stored]);
        assert_eq!(
            reopened.ingest(stored, 2_000).expect("duplicate ingest"),
            IngestOutcome::Duplicate
        );
        assert_eq!(reopened.count().expect("count"), 1);
    }

    #[test]
    fn version_1_store_gains_faults_and_keeps_readings() {
        let dir = TempDir::new().expect("create temp dir");
        let path = store_path(&dir);
        {
            let conn = Connection::open(&path).expect("create raw database");
            conn.execute_batch(MIGRATIONS[0].1).expect("first schema");
            conn.pragma_update(None, "user_version", 1u32)
                .expect("set schema version");
            conn.execute(
                "INSERT INTO readings (node_id, record_id, temperature_centi_c, received_at_ms)
                 VALUES (?1, ?2, 2150, 1000)",
                params![[1u8; 16], [1u8; 16]],
            )
            .expect("insert reading");
        }

        let storage = Storage::open(&path).expect("migrate store");
        assert_eq!(storage.count().expect("count"), 1);
        assert!(storage.recent_faults(10).expect("faults").is_empty());
    }

    #[test]
    fn a_fault_id_is_stored_once() {
        let dir = TempDir::new().expect("create temp dir");
        let mut storage = Storage::open(store_path(&dir)).expect("open fresh store");
        let fault = |sequence, detected_at_ms| {
            let record = node_faults::RecordNumber {
                prefix: 0,
                sequence,
            };
            let kind = FaultKind::OutOfRange;
            Fault::new(kind, NodeId([1; 16]), record, detected_at_ms, "x".into())
        };
        assert!(storage.record_fault(&fault(1, 10)).expect("first"));
        assert!(!storage.record_fault(&fault(1, 20)).expect("again"));
        assert!(storage.record_fault(&fault(2, 30)).expect("second"));
        assert_eq!(
            storage.recent_faults(10).expect("faults"),
            [fault(1, 10), fault(2, 30)]
        );
        assert_eq!(storage.recent_faults(1).expect("faults"), [fault(2, 30)]);
    }

    #[test]
    fn last_reading_is_the_newest_record_of_the_node() {
        let dir = TempDir::new().expect("create temp dir");
        let mut storage = Storage::open(store_path(&dir)).expect("open fresh store");
        for (record, received_at_ms) in [(reading(1, 1, 1), 10), (reading(1, 3, 3), 30)] {
            storage.ingest(record, received_at_ms).expect("ingest");
        }
        storage.ingest(reading(2, 9, 9), 90).expect("ingest");
        let last = |node| storage.last_reading(NodeId([node; 16])).expect("query");
        assert_eq!(last(1), Some((reading(1, 3, 3), 30)));
        assert_eq!(last(7), None);
    }

    #[test]
    fn open_rejects_newer_schema_version() {
        let dir = TempDir::new().expect("create temp dir");
        let path = store_path(&dir);
        {
            let conn = Connection::open(&path).expect("create raw database");
            conn.pragma_update(None, "user_version", 7u32)
                .expect("set newer schema version");
        }

        let error = Storage::open(&path).expect_err("newer schema must fail");

        match &error {
            StorageError::UnsupportedSchema {
                path: error_path,
                found,
                supported,
            } => {
                assert_eq!(error_path, &path);
                assert_eq!(*found, 7);
                assert_eq!(*supported, 6);
            }
            other => panic!("expected UnsupportedSchema, got {other:?}"),
        }
        let message = error.to_string();
        assert!(
            message.contains(&path.display().to_string()),
            "message names path: {message}"
        );
        assert!(
            message.contains("schema version 7"),
            "message names found version: {message}"
        );
        assert!(
            message.contains("supported version 6"),
            "message names supported version: {message}"
        );

        let conn = Connection::open(&path).expect("reopen raw database");
        let version: u32 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("read version");
        assert_eq!(version, 7, "failed open must not change user_version");
        let tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'readings'",
                [],
                |row| row.get(0),
            )
            .expect("table lookup");
        assert_eq!(tables, 0, "failed open must not apply migrations");
    }

    #[test]
    fn ingest_is_idempotent_on_node_and_record() {
        let dir = TempDir::new().expect("create temp dir");
        let path = store_path(&dir);
        let mut storage = Storage::open(&path).expect("open store");
        let original = reading(1, 7, 2100);

        assert_eq!(
            storage.ingest(original, 1_000).expect("first ingest"),
            IngestOutcome::Inserted
        );
        assert_eq!(
            storage
                .ingest(reading(1, 7, 9999), 5_000)
                .expect("duplicate ingest"),
            IngestOutcome::Duplicate
        );
        assert_eq!(storage.count().expect("count"), 1);
        assert_eq!(storage.recent(10).expect("recent"), vec![original]);

        let received_at_ms: i64 = storage
            .conn
            .query_row(
                "SELECT received_at_ms FROM readings WHERE node_id = ?1 AND record_id = ?2",
                params![original.node.0, original.record.0],
                |row| row.get(0),
            )
            .expect("stored timestamp");
        assert_eq!(received_at_ms, 1_000, "duplicate keeps the original row");

        assert_eq!(
            storage
                .ingest(reading(2, 7, 2200), 2_000)
                .expect("other node"),
            IngestOutcome::Inserted
        );
        assert_eq!(
            storage
                .ingest(reading(1, 8, 2300), 3_000)
                .expect("other record"),
            IngestOutcome::Inserted
        );
        assert_eq!(storage.count().expect("count"), 3);
    }

    #[test]
    fn recent_returns_most_recent_limit_in_ascending_insertion_order() {
        let dir = TempDir::new().expect("create temp dir");
        let path = store_path(&dir);
        let mut storage = Storage::open(&path).expect("open store");
        let readings: Vec<Reading> = (0..5)
            .map(|index| reading(1, index + 1, 2_000 + i16::from(index)))
            .collect();
        for (index, item) in readings.iter().enumerate() {
            assert_eq!(
                storage.ingest(*item, 1_000 + index as i64).expect("ingest"),
                IngestOutcome::Inserted
            );
        }

        assert_eq!(storage.recent(3).expect("recent"), readings[2..].to_vec());
        assert_eq!(storage.recent(5).expect("recent"), readings);
        assert_eq!(storage.recent(10).expect("recent"), readings);
        assert_eq!(storage.recent(usize::MAX).expect("recent"), readings);
        assert!(storage.recent(0).expect("recent").is_empty());
    }

    #[test]
    fn open_missing_parent_names_path() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("missing").join("fleet.db");

        let error = Storage::open(&path).expect_err("missing parent must fail");

        assert!(matches!(&error, StorageError::MissingParent { .. }));
        let message = error.to_string();
        assert!(
            message.contains(&path.display().to_string()),
            "message names path: {message}"
        );
        assert!(!path.exists());
    }

    #[test]
    fn open_invalid_paths_name_path() {
        let dir = TempDir::new().expect("create temp dir");

        let directory_path = dir.path().to_path_buf();
        let error = Storage::open(&directory_path).expect_err("directory path must fail");
        let message = error.to_string();
        assert!(
            message.contains(&directory_path.display().to_string()),
            "directory error names path: {message}"
        );

        let garbage_path = dir.path().join("garbage.db");
        std::fs::write(&garbage_path, b"this is not a sqlite database file")
            .expect("write garbage");
        let error = Storage::open(&garbage_path).expect_err("garbage file must fail");
        let message = error.to_string();
        assert!(
            message.contains(&garbage_path.display().to_string()),
            "garbage error names path: {message}"
        );
    }

    #[test]
    fn open_sets_durability_pragmas() {
        let dir = TempDir::new().expect("create temp dir");
        let path = store_path(&dir);
        let storage = Storage::open(&path).expect("open store");

        let journal_mode: String = storage
            .conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .expect("journal mode");
        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");

        let synchronous: i64 = storage
            .conn
            .query_row("PRAGMA synchronous", [], |row| row.get(0))
            .expect("synchronous");
        assert_eq!(synchronous, 2, "synchronous=FULL");

        let foreign_keys: i64 = storage
            .conn
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .expect("foreign keys");
        assert_eq!(foreign_keys, 1, "foreign_keys=ON");

        let busy_timeout: i64 = storage
            .conn
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .expect("busy timeout");
        assert_eq!(busy_timeout, 5000);
    }

    fn config_node() -> NodeId {
        NodeId([42; 16])
    }

    fn assert_accepted(result: DesiredResult, revision: u32) {
        match result {
            DesiredResult::Accepted { desired, .. } => {
                assert_eq!(desired.revision, revision);
            }
            DesiredResult::Rejected { reason, .. } => {
                panic!("unexpected rejection: {reason:?}")
            }
        }
    }

    fn assert_revision_not_newer(
        storage: &mut Storage,
        node: NodeId,
        base: Option<u32>,
        revision: u32,
    ) {
        let before_desired = storage.desired_config(node).expect("query");
        let before_applied = storage.applied_config(node).expect("query");
        match storage
            .request_desired(node, base, revision, 1_000, 1_000)
            .expect("request desired")
        {
            DesiredResult::Rejected {
                reason: RejectReason::RevisionNotNewer,
                desired,
                applied,
            } => {
                assert_eq!(desired, before_desired);
                assert_eq!(applied, before_applied);
            }
            DesiredResult::Rejected {
                reason: RejectReason::BaseMismatch,
                ..
            } => panic!("unexpected base mismatch"),
            DesiredResult::Accepted { .. } => panic!("expected RevisionNotNewer rejection"),
        }
    }

    #[test]
    fn request_desired_with_base_zero_matches_absent_desired() {
        let dir = TempDir::new().expect("create temp dir");
        let mut storage = Storage::open(store_path(&dir)).expect("open fresh store");
        assert_eq!(storage.schema_version().expect("schema version"), 6);

        match storage
            .request_desired(config_node(), Some(0), 1, 1000, 1_000)
            .expect("request desired")
        {
            DesiredResult::Accepted { desired, applied } => {
                assert_eq!(desired.revision, 1);
                assert_eq!(desired.requested_at_ms, 1_000);
                assert_eq!(applied, None);
            }
            DesiredResult::Rejected { reason, .. } => {
                panic!("base 0 against absent desired must be accepted: {reason:?}")
            }
        }
    }

    #[test]
    fn request_desired_accepts_revision_newer_than_desired_and_applied() {
        let dir = TempDir::new().expect("create temp dir");
        let mut storage = Storage::open(store_path(&dir)).expect("open fresh store");
        storage
            .record_applied(config_node(), 3, 1000, 2_000)
            .expect("seed applied");

        assert_accepted(
            storage
                .request_desired(config_node(), None, 4, 2000, 3_000)
                .expect("request desired"),
            4,
        );

        let rows = storage.desired_configs().expect("desired configs");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].revision, 4);
        assert_eq!(rows[0].interval_ms, 2000);
        assert_eq!(rows[0].requested_at_ms, 3_000);
        assert_eq!(
            storage.applied_configs().expect("applied configs"),
            vec![AppliedConfig {
                node: config_node(),
                revision: 3,
                interval_ms: 1000,
                applied_at_ms: 2_000,
            }]
        );
    }

    #[test]
    fn request_desired_rejects_base_mismatch_without_writing() {
        let dir = TempDir::new().expect("create temp dir");
        let mut storage = Storage::open(store_path(&dir)).expect("open fresh store");
        assert_accepted(
            storage
                .request_desired(config_node(), None, 5, 1000, 1_000)
                .expect("request desired"),
            5,
        );

        match storage
            .request_desired(config_node(), Some(4), 6, 2000, 2_000)
            .expect("request desired")
        {
            DesiredResult::Rejected {
                reason: RejectReason::BaseMismatch,
                desired,
                applied,
            } => {
                assert_eq!(desired.map(|c| c.revision), Some(5));
                assert_eq!(applied, None);
            }
            other => panic!("expected base mismatch rejection, got {other:?}"),
        }

        // No write happened.
        let desired = storage.desired_config(config_node()).expect("query");
        assert_eq!(
            desired.map(|c| (c.revision, c.interval_ms, c.requested_at_ms)),
            Some((5, 1000, 1_000))
        );
        assert_eq!(
            storage.applied_configs().expect("query"),
            Vec::<AppliedConfig>::new()
        );
    }

    #[test]
    fn request_desired_rejects_stale_revisions() {
        let dir = TempDir::new().expect("create temp dir");
        let mut storage = Storage::open(store_path(&dir)).expect("open fresh store");
        assert_accepted(
            storage
                .request_desired(config_node(), None, 5, 1000, 1_000)
                .expect("request desired"),
            5,
        );
        assert!(
            storage
                .record_applied(config_node(), 3, 1000, 2_000)
                .expect("record applied")
        );

        // Equal to max(desired, applied) is not newer.
        assert_revision_not_newer(&mut storage, config_node(), Some(5), 5);
        // Older than max(desired, applied).
        assert_revision_not_newer(&mut storage, config_node(), None, 4);

        // Newer than both: accepted, applied snapshot carried along.
        assert_accepted(
            storage
                .request_desired(config_node(), Some(5), 6, 3000, 3_000)
                .expect("request desired"),
            6,
        );
        assert_eq!(
            storage
                .applied_config(config_node())
                .expect("query")
                .map(|c| c.revision),
            Some(3)
        );

        // Once applied (8) is ahead of desired (6), desired must beat it too.
        assert!(
            storage
                .record_applied(config_node(), 8, 1000, 4_000)
                .expect("record applied")
        );
        assert_revision_not_newer(&mut storage, config_node(), Some(6), 7);

        assert_accepted(
            storage
                .request_desired(config_node(), Some(6), 9, 5000, 5_000)
                .expect("request desired"),
            9,
        );
    }

    #[test]
    fn record_applied_upserts_newer_only() {
        let dir = TempDir::new().expect("create temp dir");
        let mut storage = Storage::open(store_path(&dir)).expect("open fresh store");

        assert!(
            storage
                .record_applied(config_node(), 3, 1000, 1_000)
                .expect("first")
        );
        assert!(
            !storage
                .record_applied(config_node(), 3, 2000, 2_000)
                .expect("equal is no-op")
        );
        assert!(
            !storage
                .record_applied(config_node(), 2, 3000, 3_000)
                .expect("older is no-op")
        );
        assert!(
            storage
                .record_applied(config_node(), 5, 4000, 4_000)
                .expect("newer updates")
        );

        let applied = storage
            .applied_config(config_node())
            .expect("query")
            .expect("row");
        assert_eq!(applied.revision, 5);
        assert_eq!(applied.interval_ms, 4000);
        assert_eq!(applied.applied_at_ms, 4_000);
        assert_eq!(storage.applied_configs().expect("all"), vec![applied]);
    }

    #[test]
    fn desired_and_applied_survive_reopen() {
        let dir = TempDir::new().expect("create temp dir");
        let path = store_path(&dir);
        {
            let mut storage = Storage::open(&path).expect("open fresh store");
            assert_accepted(
                storage
                    .request_desired(config_node(), None, 2, 1000, 1_000)
                    .expect("request desired"),
                2,
            );
            assert!(
                storage
                    .record_applied(config_node(), 2, 1000, 2_000)
                    .expect("record applied")
            );
        }

        let reopened = Storage::open(&path).expect("reopen store");
        assert_eq!(reopened.schema_version().expect("schema version"), 6);
        assert_eq!(
            reopened
                .desired_config(config_node())
                .expect("query")
                .map(|c| c.revision),
            Some(2)
        );
        assert_eq!(
            reopened
                .applied_config(config_node())
                .expect("query")
                .map(|c| c.revision),
            Some(2)
        );
    }

    #[test]
    fn config_tables_exist_at_the_newest_schema_version_with_checks() {
        let dir = TempDir::new().expect("create temp dir");
        let storage = Storage::open(store_path(&dir)).expect("open fresh store");
        assert_eq!(storage.schema_version().expect("schema version"), 6);

        let count: i64 = storage
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name IN ('desired_configs', 'applied_configs')",
                [],
                |row| row.get(0),
            )
            .expect("table lookup");
        assert_eq!(count, 2);

        // revision must be positive.
        assert!(
            storage
                .conn
                .execute(
                    "INSERT INTO desired_configs (node_id, revision, interval_ms, requested_at_ms)
                 VALUES (?1, ?2, ?3, ?4)",
                    params![config_node().0, 0, 1000, 1],
                )
                .is_err()
        );
        // node_id must be exactly 16 bytes.
        assert!(
            storage
                .conn
                .execute(
                    "INSERT INTO desired_configs (node_id, revision, interval_ms, requested_at_ms)
                 VALUES (?1, ?2, ?3, ?4)",
                    params![vec![1u8; 15], 1, 1000, 1],
                )
                .is_err()
        );
    }

    fn ota_sha(byte: u8) -> String {
        format!("{byte:02x}").repeat(32)
    }

    fn ota_meta(sha_byte: u8, version: u32, bytes_len: u64) -> OtaPackageMeta {
        OtaPackageMeta {
            sha256: ota_sha(sha_byte),
            kind: OtaKind::PiOs,
            target: "pi-gateway".to_string(),
            version,
            label: format!("0.{version}.0"),
            size: bytes_len,
            manifest_json: format!("{{\"schema\":1,\"version\":{version}}}"),
        }
    }

    fn store_ota(storage: &mut Storage, version: u32, now_ms: i64) -> OtaPackageMeta {
        let bytes = vec![version as u8; 12];
        let meta = ota_meta(version as u8, version, bytes.len() as u64);
        assert!(
            storage
                .store_ota_package(&meta, &bytes, now_ms)
                .expect("store package")
        );
        meta
    }

    fn device_list(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| (*id).to_string()).collect()
    }

    fn ota_report(device: &str, version: u32, state: DeviceState, detail: &str) -> HeartbeatReport {
        HeartbeatReport {
            device_id: device.to_string(),
            kind: OtaKind::PiOs,
            target: "pi-gateway".to_string(),
            installed_version: version,
            installed_sha256: (version > 0).then(|| ota_sha(version as u8)),
            state,
            detail: detail.to_string(),
            attempt_sha256: None,
        }
    }

    fn delivery_ack(
        device: &str,
        meta: &OtaPackageMeta,
        outcome: DeliveryOutcome,
        active_version: u32,
        detail: &str,
    ) -> DeliveryAck {
        DeliveryAck {
            device_id: device.to_string(),
            kind: OtaKind::PiOs,
            target: "pi-gateway".to_string(),
            version: meta.version,
            sha256: meta.sha256.clone(),
            outcome,
            active_version,
            active_sha256: (active_version > 0).then(|| ota_sha(active_version as u8)),
            detail: detail.to_string(),
        }
    }

    #[test]
    fn version_3_store_gains_ota_tables_and_keeps_configs() {
        let dir = TempDir::new().expect("create temp dir");
        let path = store_path(&dir);
        {
            let conn = Connection::open(&path).expect("create raw database");
            for &(_, sql) in MIGRATIONS.iter().take(3) {
                conn.execute_batch(sql).expect("apply older migration");
            }
            conn.pragma_update(None, "user_version", 3u32)
                .expect("set schema version 3");
            conn.execute(
                "INSERT INTO desired_configs (node_id, revision, interval_ms, requested_at_ms)
                 VALUES (?1, 2, 1000, 500)",
                params![config_node().0],
            )
            .expect("insert desired config");
        }

        let storage = Storage::open(&path).expect("migrate store");
        assert_eq!(storage.schema_version().expect("schema version"), 6);
        assert_eq!(
            storage
                .desired_config(config_node())
                .expect("query")
                .map(|config| config.revision),
            Some(2)
        );
        let count: i64 = storage
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name IN
                     ('ota_packages', 'ota_devices', 'ota_rollouts', 'ota_rollout_devices')",
                [],
                |row| row.get(0),
            )
            .expect("table lookup");
        assert_eq!(count, 4);
    }

    #[test]
    fn ota_tables_exist_with_checks_at_the_newest_schema_version() {
        let dir = TempDir::new().expect("create temp dir");
        let storage = Storage::open(store_path(&dir)).expect("open fresh store");
        assert_eq!(storage.schema_version().expect("schema version"), 6);

        let count: i64 = storage
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name IN
                     ('ota_packages', 'ota_devices', 'ota_rollouts', 'ota_rollout_devices')",
                [],
                |row| row.get(0),
            )
            .expect("table lookup");
        assert_eq!(count, 4);

        // sha256 must be 64 characters.
        assert!(
            storage
                .conn
                .execute(
                    "INSERT INTO ota_packages
                         (sha256, kind, target, version, label, size, manifest_json, package, uploaded_at_ms)
                     VALUES ('short', 'pi-os', 'pi-gateway', 1, '0.1.0', 1, '{}', x'00', 1)",
                    [],
                )
                .is_err()
        );
        // kind must be pi-os or stm32-node.
        assert!(
            storage
                .conn
                .execute(
                    "INSERT INTO ota_packages
                         (sha256, kind, target, version, label, size, manifest_json, package, uploaded_at_ms)
                     VALUES (?1, 'other', 'pi-gateway', 1, '0.1.0', 1, '{}', x'00', 1)",
                    [ota_sha(1)],
                )
                .is_err()
        );
        // device state is constrained.
        assert!(
            storage
                .conn
                .execute(
                    "INSERT INTO ota_devices
                         (device_id, kind, target, installed_version, installed_sha256, state, detail,
                          last_heartbeat_at_ms, heartbeat_stale, updated_at_ms)
                     VALUES ('d1', 'pi-os', 'pi-gateway', 0, NULL, 'unknown', '', 1, 0, 1)",
                    [],
                )
                .is_err()
        );
        // A rollout must reference a stored package.
        assert!(
            storage
                .conn
                .execute(
                    "INSERT INTO ota_rollouts
                         (kind, target, version, sha256, state, canary_device, created_at_ms, updated_at_ms)
                     VALUES ('pi-os', 'pi-gateway', 1, ?1, 'in_progress', 'd1', 1, 1)",
                    [ota_sha(9)],
                )
                .is_err()
        );
        // A rollout device must reference a stored rollout.
        assert!(
            storage
                .conn
                .execute(
                    "INSERT INTO ota_rollout_devices
                         (rollout_id, device_id, position, state, detail, updated_at_ms)
                     VALUES (99, 'd1', 0, 'pending', '', 1)",
                    [],
                )
                .is_err()
        );
    }

    #[test]
    fn ota_package_store_is_idempotent_and_readable() {
        let dir = TempDir::new().expect("create temp dir");
        let mut storage = Storage::open(store_path(&dir)).expect("open fresh store");
        let meta = store_ota(&mut storage, 2, 1_000);
        let bytes = vec![2u8; 12];

        // A duplicate sha256 is a no-op keeping the original row.
        let mut duplicate = meta.clone();
        duplicate.label = "other".to_string();
        assert!(
            !storage
                .store_ota_package(&duplicate, &bytes, 2_000)
                .expect("duplicate")
        );

        let stored = storage
            .ota_package(&meta.sha256)
            .expect("read")
            .expect("package");
        assert_eq!(stored.meta, meta);
        assert_eq!(stored.bytes, bytes);
        assert_eq!(
            storage.ota_package_meta(&meta.sha256).expect("meta"),
            Some(meta.clone())
        );
        assert_eq!(storage.ota_package(&ota_sha(9)).expect("missing"), None);
        assert_eq!(
            storage.ota_package_meta(&ota_sha(9)).expect("missing"),
            None
        );
    }

    #[test]
    fn ota_package_store_validates_metadata() {
        let dir = TempDir::new().expect("create temp dir");
        let mut storage = Storage::open(store_path(&dir)).expect("open fresh store");
        let bytes = vec![1u8; 4];

        let mut short_sha = ota_meta(1, 1, 4);
        short_sha.sha256 = "abc".to_string();
        assert!(matches!(
            storage.store_ota_package(&short_sha, &bytes, 1_000),
            Err(StorageError::InvalidOta { .. })
        ));

        let mut zero_version = ota_meta(1, 1, 4);
        zero_version.version = 0;
        assert!(matches!(
            storage.store_ota_package(&zero_version, &bytes, 1_000),
            Err(StorageError::InvalidOta { .. })
        ));

        let wrong_size = ota_meta(1, 1, 5);
        assert!(matches!(
            storage.store_ota_package(&wrong_size, &bytes, 1_000),
            Err(StorageError::InvalidOta { .. })
        ));
        assert_eq!(storage.ota_package(&ota_sha(1)).expect("read"), None);
    }

    #[test]
    fn create_rollout_validates_package_and_devices() {
        let dir = TempDir::new().expect("create temp dir");
        let mut storage = Storage::open(store_path(&dir)).expect("open fresh store");
        let meta = store_ota(&mut storage, 2, 1_000);
        let devices = device_list(&["pi-gateway-01", "pi-gateway-02"]);

        // Unknown package.
        match storage.create_ota_rollout(
            OtaKind::PiOs,
            "pi-gateway",
            2,
            &ota_sha(9),
            &devices,
            2_000,
        ) {
            Err(RolloutError::UnknownPackage(sha)) => assert_eq!(sha, ota_sha(9)),
            other => panic!("expected UnknownPackage, got {other:?}"),
        }
        // Kind, target, and version must match the stored package.
        for (kind, target, version) in [
            (OtaKind::Stm32Node, "pi-gateway", 2),
            (OtaKind::PiOs, "other-target", 2),
            (OtaKind::PiOs, "pi-gateway", 3),
        ] {
            match storage.create_ota_rollout(kind, target, version, &meta.sha256, &devices, 2_000) {
                Err(RolloutError::PackageMismatch {
                    package_kind,
                    package_target,
                    package_version,
                    ..
                }) => {
                    assert_eq!(package_kind, OtaKind::PiOs);
                    assert_eq!(package_target, "pi-gateway");
                    assert_eq!(package_version, 2);
                }
                other => panic!("expected PackageMismatch, got {other:?}"),
            }
        }
        // Device list rules: 1..=32 unique non-empty.
        for bad in [
            Vec::new(),
            device_list(&["pi-gateway-01", "pi-gateway-01"]),
            device_list(&["pi-gateway-01", ""]),
            (0..33)
                .map(|index| format!("device-{index}"))
                .collect::<Vec<_>>(),
        ] {
            assert!(matches!(
                storage.create_ota_rollout(
                    OtaKind::PiOs,
                    "pi-gateway",
                    2,
                    &meta.sha256,
                    &bad,
                    2_000
                ),
                Err(RolloutError::InvalidDevices(_))
            ));
        }
        // Nothing was written by any rejected request.
        let status = storage.ota_status(2_000, 15_000).expect("status");
        assert!(status.rollouts.is_empty());
        assert!(status.devices.is_empty());

        // A valid create inserts the rollout and pending device rows in order.
        let rollout = storage
            .create_ota_rollout(
                OtaKind::PiOs,
                "pi-gateway",
                2,
                &meta.sha256,
                &devices,
                2_000,
            )
            .expect("create rollout");
        assert_eq!(rollout.id, 1);
        assert_eq!(rollout.kind, OtaKind::PiOs);
        assert_eq!(rollout.target, "pi-gateway");
        assert_eq!(rollout.version, 2);
        assert_eq!(rollout.sha256, meta.sha256);
        assert_eq!(rollout.state, RolloutState::InProgress);
        assert_eq!(rollout.canary_device, "pi-gateway-01");
        assert_eq!(rollout.created_at_ms, 2_000);
        assert_eq!(rollout.updated_at_ms, 2_000);
        assert_eq!(
            rollout.devices,
            vec![
                RolloutDevice {
                    device_id: "pi-gateway-01".into(),
                    position: 0,
                    state: RolloutDeviceState::Pending,
                    detail: String::new(),
                    updated_at_ms: 2_000,
                },
                RolloutDevice {
                    device_id: "pi-gateway-02".into(),
                    position: 1,
                    state: RolloutDeviceState::Pending,
                    detail: String::new(),
                    updated_at_ms: 2_000,
                },
            ]
        );
        // The maximum of 32 devices is accepted.
        let many: Vec<String> = (0..32).map(|index| format!("bulk-{index:02}")).collect();
        let rollout = storage
            .create_ota_rollout(OtaKind::PiOs, "pi-gateway", 2, &meta.sha256, &many, 3_000)
            .expect("create 32-device rollout");
        assert_eq!(rollout.devices.len(), 32);
        assert_eq!(rollout.devices[31].position, 31);
    }

    #[test]
    fn create_rollout_returns_existing_and_rejects_busy_devices() {
        let dir = TempDir::new().expect("create temp dir");
        let mut storage = Storage::open(store_path(&dir)).expect("open fresh store");
        let meta = store_ota(&mut storage, 2, 1_000);
        let devices = device_list(&["pi-gateway-01", "pi-gateway-02"]);
        let first = storage
            .create_ota_rollout(
                OtaKind::PiOs,
                "pi-gateway",
                2,
                &meta.sha256,
                &devices,
                2_000,
            )
            .expect("create rollout");

        // Repeating the identical request returns the existing rollout.
        match storage.create_ota_rollout(
            OtaKind::PiOs,
            "pi-gateway",
            2,
            &meta.sha256,
            &devices,
            3_000,
        ) {
            Err(RolloutError::Existing(existing)) => assert_eq!(*existing, first),
            other => panic!("expected Existing, got {other:?}"),
        }
        // A different device order is not identical, and its first device is busy.
        let reversed = device_list(&["pi-gateway-02", "pi-gateway-01"]);
        match storage.create_ota_rollout(
            OtaKind::PiOs,
            "pi-gateway",
            2,
            &meta.sha256,
            &reversed,
            3_000,
        ) {
            Err(RolloutError::DeviceBusy(device)) => assert_eq!(device, "pi-gateway-02"),
            other => panic!("expected DeviceBusy, got {other:?}"),
        }
        // A new package version cannot start while a listed device is busy.
        let meta3 = store_ota(&mut storage, 3, 3_000);
        match storage.create_ota_rollout(
            OtaKind::PiOs,
            "pi-gateway",
            3,
            &meta3.sha256,
            &device_list(&["pi-gateway-02"]),
            4_000,
        ) {
            Err(RolloutError::DeviceBusy(device)) => assert_eq!(device, "pi-gateway-02"),
            other => panic!("expected DeviceBusy, got {other:?}"),
        }

        // Pausing the rollout stops it blocking a new rollout, and an
        // identical request still returns the paused rollout as Existing.
        let paused = storage
            .record_ota_heartbeat(
                &ota_report(
                    "pi-gateway-01",
                    1,
                    DeviceState::RolledBack,
                    "health_check_failed",
                ),
                5_000,
            )
            .expect("heartbeat");
        assert_eq!(
            paused.rollout_event,
            Some(RolloutEvent::Paused {
                rollout_id: first.id,
                version: 2,
                device_id: "pi-gateway-01".into(),
                reason: PauseReason::RolledBack,
            })
        );
        match storage.create_ota_rollout(
            OtaKind::PiOs,
            "pi-gateway",
            2,
            &meta.sha256,
            &devices,
            6_000,
        ) {
            Err(RolloutError::Existing(existing)) => {
                assert_eq!(existing.id, first.id);
                assert_eq!(existing.state, RolloutState::Paused);
                assert_eq!(existing.updated_at_ms, 5_000);
                assert_eq!(existing.devices[0].state, RolloutDeviceState::RolledBack);
            }
            other => panic!("expected Existing paused rollout, got {other:?}"),
        }
        let next = storage
            .create_ota_rollout(
                OtaKind::PiOs,
                "pi-gateway",
                3,
                &meta3.sha256,
                &devices,
                7_000,
            )
            .expect("new rollout after pause");
        assert_eq!(next.id, first.id + 1);
        assert_eq!(next.state, RolloutState::InProgress);
        assert_eq!(next.version, 3);
    }

    #[test]
    fn heartbeat_upserts_devices_and_gates_non_canary_until_canary_is_active() {
        let dir = TempDir::new().expect("create temp dir");
        let mut storage = Storage::open(store_path(&dir)).expect("open fresh store");
        let meta = store_ota(&mut storage, 2, 1_000);
        let devices = device_list(&["pi-gateway-01", "pi-gateway-02"]);
        let rollout = storage
            .create_ota_rollout(
                OtaKind::PiOs,
                "pi-gateway",
                2,
                &meta.sha256,
                &devices,
                2_000,
            )
            .expect("create rollout");
        let offer = OtaUpdateOffer::from(&meta);

        // The canary heartbeat is offered the update and its row starts.
        let result = storage
            .record_ota_heartbeat(
                &ota_report("pi-gateway-01", 1, DeviceState::Active, "healthy"),
                3_000,
            )
            .expect("canary heartbeat");
        assert_eq!(result.update, Some(offer.clone()));
        assert!(!result.recovered);
        assert_eq!(result.rollout_event, None);
        let status = storage.ota_status(3_000, 15_000).expect("status");
        assert_eq!(status.devices.len(), 1);
        assert_eq!(
            status.devices[0],
            OtaDeviceStatus {
                device_id: "pi-gateway-01".into(),
                kind: OtaKind::PiOs,
                target: "pi-gateway".into(),
                installed_version: 1,
                installed_sha256: Some(ota_sha(1)),
                state: DeviceState::Active,
                detail: "healthy".into(),
                last_heartbeat_at_ms: 3_000,
                heartbeat: HeartbeatHealth::Online,
            }
        );
        assert_eq!(
            status.rollouts[0].devices[0].state,
            RolloutDeviceState::InProgress
        );

        // A non-canary heartbeat is not offered while the canary is only
        // in_progress.
        let result = storage
            .record_ota_heartbeat(
                &ota_report("pi-gateway-02", 1, DeviceState::Active, "healthy"),
                4_000,
            )
            .expect("non-canary heartbeat");
        assert_eq!(result.update, None);
        let status = storage.ota_status(4_000, 15_000).expect("status");
        assert_eq!(
            status.rollouts[0].devices[1].state,
            RolloutDeviceState::Pending
        );

        // Canary activating keeps the row in_progress and offers nothing.
        let result = storage
            .record_ota_heartbeat(
                &ota_report("pi-gateway-01", 1, DeviceState::Activating, "activating"),
                5_000,
            )
            .expect("canary activating");
        assert_eq!(result.update, None);
        let status = storage.ota_status(5_000, 15_000).expect("status");
        assert_eq!(status.devices[0].state, DeviceState::Activating);
        assert_eq!(
            status.rollouts[0].devices[0].state,
            RolloutDeviceState::InProgress
        );
        assert_eq!(status.rollouts[0].devices[0].detail, "activating");
        assert_eq!(status.rollouts[0].state, RolloutState::InProgress);

        // Canary active at the rollout version unlocks the non-canary.
        let result = storage
            .record_ota_heartbeat(
                &ota_report("pi-gateway-01", 2, DeviceState::Active, "healthy"),
                6_000,
            )
            .expect("canary active");
        assert_eq!(result.update, None);
        assert_eq!(result.rollout_event, None);
        let status = storage.ota_status(6_000, 15_000).expect("status");
        assert_eq!(
            status.rollouts[0].devices[0].state,
            RolloutDeviceState::Active
        );
        assert_eq!(status.rollouts[0].devices[0].detail, "healthy");

        let result = storage
            .record_ota_heartbeat(
                &ota_report("pi-gateway-02", 1, DeviceState::Active, "healthy"),
                7_000,
            )
            .expect("non-canary heartbeat");
        assert_eq!(result.update, Some(offer));
        assert_eq!(result.rollout_event, None);
        let status = storage.ota_status(7_000, 15_000).expect("status");
        assert_eq!(
            status.rollouts[0].devices[1].state,
            RolloutDeviceState::InProgress
        );
        assert_eq!(status.rollouts[0].state, RolloutState::InProgress);

        // The last active report completes the rollout.
        let result = storage
            .record_ota_heartbeat(
                &ota_report("pi-gateway-02", 2, DeviceState::Active, "healthy"),
                8_000,
            )
            .expect("non-canary active");
        assert_eq!(result.update, None);
        assert_eq!(
            result.rollout_event,
            Some(RolloutEvent::Completed {
                rollout_id: rollout.id,
                version: 2,
            })
        );
        let status = storage.ota_status(8_000, 15_000).expect("status");
        assert_eq!(status.rollouts[0].state, RolloutState::Completed);
        assert_eq!(status.rollouts[0].updated_at_ms, 8_000);
        assert_eq!(
            status.rollouts[0].devices[1].state,
            RolloutDeviceState::Active
        );
    }

    #[test]
    fn heartbeat_pauses_rollout_on_rolled_back_and_failed() {
        let dir = TempDir::new().expect("create temp dir");
        let mut storage = Storage::open(store_path(&dir)).expect("open fresh store");
        let meta2 = store_ota(&mut storage, 2, 1_000);
        let devices = device_list(&["pi-gateway-01", "pi-gateway-02"]);
        let rollout2 = storage
            .create_ota_rollout(
                OtaKind::PiOs,
                "pi-gateway",
                2,
                &meta2.sha256,
                &devices,
                2_000,
            )
            .expect("create v2 rollout");
        // Offer, then roll back on the canary.
        assert!(
            storage
                .record_ota_heartbeat(
                    &ota_report("pi-gateway-01", 1, DeviceState::Active, "healthy"),
                    3_000
                )
                .expect("heartbeat")
                .update
                .is_some()
        );
        let result = storage
            .record_ota_heartbeat(
                &ota_report(
                    "pi-gateway-01",
                    1,
                    DeviceState::RolledBack,
                    "health_check_failed",
                ),
                4_000,
            )
            .expect("rolled back heartbeat");
        assert_eq!(result.update, None);
        assert_eq!(
            result.rollout_event,
            Some(RolloutEvent::Paused {
                rollout_id: rollout2.id,
                version: 2,
                device_id: "pi-gateway-01".into(),
                reason: PauseReason::RolledBack,
            })
        );
        let status = storage.ota_status(4_000, 15_000).expect("status");
        assert_eq!(status.rollouts[0].state, RolloutState::Paused);
        assert_eq!(status.rollouts[0].updated_at_ms, 4_000);
        assert_eq!(
            status.rollouts[0].devices[0].state,
            RolloutDeviceState::RolledBack
        );
        assert_eq!(status.rollouts[0].devices[0].detail, "health_check_failed");
        assert_eq!(
            status.rollouts[0].devices[1].state,
            RolloutDeviceState::Pending
        );
        assert_eq!(status.devices[0].state, DeviceState::RolledBack);

        // A non-canary failure on a new rollout also pauses it.
        let meta3 = store_ota(&mut storage, 3, 5_000);
        let rollout3 = storage
            .create_ota_rollout(
                OtaKind::PiOs,
                "pi-gateway",
                3,
                &meta3.sha256,
                &devices,
                5_000,
            )
            .expect("create v3 rollout");
        // Canary is active at v2, so it is offered v3.
        let result = storage
            .record_ota_heartbeat(
                &ota_report("pi-gateway-01", 2, DeviceState::Active, "healthy"),
                6_000,
            )
            .expect("heartbeat");
        assert_eq!(result.update, Some(OtaUpdateOffer::from(&meta3)));
        // Canary becomes active at v3.
        let result = storage
            .record_ota_heartbeat(
                &ota_report("pi-gateway-01", 3, DeviceState::Active, "healthy"),
                7_000,
            )
            .expect("heartbeat");
        assert_eq!(result.rollout_event, None);
        // Non-canary is offered v3 and fails.
        let result = storage
            .record_ota_heartbeat(
                &ota_report("pi-gateway-02", 2, DeviceState::Active, "healthy"),
                8_000,
            )
            .expect("heartbeat");
        assert_eq!(result.update, Some(OtaUpdateOffer::from(&meta3)));
        let result = storage
            .record_ota_heartbeat(
                &ota_report(
                    "pi-gateway-02",
                    2,
                    DeviceState::Failed,
                    "rejected:downgrade",
                ),
                9_000,
            )
            .expect("failed heartbeat");
        assert_eq!(result.update, None);
        assert_eq!(
            result.rollout_event,
            Some(RolloutEvent::Paused {
                rollout_id: rollout3.id,
                version: 3,
                device_id: "pi-gateway-02".into(),
                reason: PauseReason::Failed,
            })
        );
        let status = storage.ota_status(9_000, 15_000).expect("status");
        let v3 = status
            .rollouts
            .iter()
            .find(|rollout| rollout.id == rollout3.id)
            .expect("v3 rollout");
        assert_eq!(v3.state, RolloutState::Paused);
        assert_eq!(v3.devices[1].state, RolloutDeviceState::Failed);
        assert_eq!(v3.devices[1].detail, "rejected:downgrade");
        // Paused rollouts offer nothing.
        let result = storage
            .record_ota_heartbeat(
                &ota_report("pi-gateway-01", 3, DeviceState::Active, "healthy"),
                10_000,
            )
            .expect("heartbeat");
        assert_eq!(result.update, None);
    }

    /// A store with one `in_progress` rollout of version 5 to one device.
    fn one_device_rollout(dir: &TempDir) -> (Storage, OtaPackageMeta) {
        let mut storage = Storage::open(store_path(dir)).expect("open fresh store");
        let meta = store_ota(&mut storage, 5, 1_000);
        let devices = device_list(&["pi-gateway-01"]);
        storage
            .create_ota_rollout(
                OtaKind::PiOs,
                "pi-gateway",
                5,
                &meta.sha256,
                &devices,
                2_000,
            )
            .expect("create rollout");
        (storage, meta)
    }

    fn rollout_state(storage: &Storage) -> (RolloutState, RolloutDeviceState, String) {
        let status = storage.ota_status(9_000, 15_000).expect("status");
        let rollout = &status.rollouts[0];
        let device = &rollout.devices[0];
        (rollout.state, device.state, device.detail.clone())
    }

    #[test]
    fn a_device_that_lost_its_offer_is_offered_the_package_again() {
        let dir = TempDir::new().expect("create temp dir");
        let (mut storage, meta) = one_device_rollout(&dir);
        let offer = Some(OtaUpdateOffer::from(&meta));
        let polling = ota_report("pi-gateway-01", 1, DeviceState::Active, "healthy");
        let updating = HeartbeatReport {
            attempt_sha256: Some(meta.sha256.clone()),
            ..ota_report("pi-gateway-01", 1, DeviceState::Activating, "updating")
        };
        // Offered, downloading, then polling again after a restart.
        for (report, expected) in [(&polling, &offer), (&updating, &None), (&polling, &offer)] {
            let result = storage
                .record_ota_heartbeat(report, 3_000)
                .expect("heartbeat");
            assert_eq!(&result.update, expected);
            assert_eq!(result.rollout_event, None);
        }
    }

    #[test]
    fn a_failure_of_another_package_leaves_the_rollout_alone() {
        let dir = TempDir::new().expect("create temp dir");
        let (mut storage, meta) = one_device_rollout(&dir);
        for state in [DeviceState::Failed, DeviceState::RolledBack] {
            let old_failure = HeartbeatReport {
                attempt_sha256: Some(ota_sha(4)),
                ..ota_report("pi-gateway-01", 1, state, "health_check_failed")
            };
            let result = storage
                .record_ota_heartbeat(&old_failure, 3_000)
                .expect("heartbeat");
            assert_eq!(result.rollout_event, None);
            assert_eq!(result.update, Some(OtaUpdateOffer::from(&meta)));
            assert_eq!(rollout_state(&storage).0, RolloutState::InProgress);
        }
        let ack = DeliveryAck {
            sha256: ota_sha(4),
            ..delivery_ack(
                "pi-gateway-01",
                &meta,
                DeliveryOutcome::RolledBack,
                1,
                "health_check_failed",
            )
        };
        let event = storage.record_ota_delivery_ack(&ack, 4_000).expect("ack");
        assert_eq!(event, None);

        let own_failure = HeartbeatReport {
            attempt_sha256: Some(meta.sha256.clone()),
            ..ota_report("pi-gateway-01", 1, DeviceState::Failed, "rejected:x")
        };
        storage
            .record_ota_heartbeat(&own_failure, 5_000)
            .expect("heartbeat");
        assert_eq!(
            rollout_state(&storage),
            (
                RolloutState::Paused,
                RolloutDeviceState::Failed,
                "rejected:x".into()
            )
        );
    }

    #[test]
    fn a_resumed_rollout_offers_the_package_again() {
        let dir = TempDir::new().expect("create temp dir");
        let (mut storage, meta) = one_device_rollout(&dir);
        let failed = HeartbeatReport {
            attempt_sha256: Some(meta.sha256.clone()),
            ..ota_report(
                "pi-gateway-01",
                1,
                DeviceState::Failed,
                "rejected:download_failed",
            )
        };
        storage.record_ota_heartbeat(&failed, 3_000).expect("fail");
        assert_eq!(rollout_state(&storage).0, RolloutState::Paused);

        let resumed = storage.resume_ota_rollout(1, 4_000).expect("resume");
        assert_eq!(resumed.state, RolloutState::InProgress);
        assert_eq!(resumed.devices[0].state, RolloutDeviceState::Pending);

        // The device still reports the old failure when it polls.
        let result = storage.record_ota_heartbeat(&failed, 5_000).expect("poll");
        assert_eq!(result.rollout_event, None);
        assert_eq!(result.update, Some(OtaUpdateOffer::from(&meta)));

        // Failing again after the offer pauses the rollout again.
        storage.record_ota_heartbeat(&failed, 6_000).expect("fail");
        assert_eq!(rollout_state(&storage).0, RolloutState::Paused);

        storage.resume_ota_rollout(1, 7_000).expect("resume");
        let active = ota_report("pi-gateway-01", 5, DeviceState::Active, "activated");
        storage
            .record_ota_heartbeat(&active, 8_000)
            .expect("active");
        assert_eq!(rollout_state(&storage).0, RolloutState::Completed);
        assert!(matches!(
            storage.resume_ota_rollout(1, 9_000),
            Err(RolloutError::WrongState(RolloutState::Completed))
        ));
    }

    #[test]
    fn a_rollout_does_not_resume_without_its_devices() {
        let dir = TempDir::new().expect("create temp dir");
        let (mut storage, meta) = one_device_rollout(&dir);
        let polling = ota_report("pi-gateway-01", 1, DeviceState::Active, "healthy");
        storage
            .record_ota_heartbeat(&polling, 3_000)
            .expect("heartbeat");
        storage
            .sweep_stale_heartbeats(60_000, 15_000)
            .expect("sweep");
        assert_eq!(rollout_state(&storage).0, RolloutState::Paused);
        assert!(matches!(
            storage.resume_ota_rollout(1, 61_000),
            Err(RolloutError::DeviceOffline(device)) if device == "pi-gateway-01"
        ));

        storage
            .record_ota_heartbeat(&polling, 62_000)
            .expect("heartbeat");
        storage.resume_ota_rollout(1, 63_000).expect("resume");
        storage
            .sweep_stale_heartbeats(63_001, 15_000)
            .expect("sweep");
        assert_eq!(rollout_state(&storage).0, RolloutState::InProgress);

        // Another rollout took the device while this one was paused.
        storage
            .sweep_stale_heartbeats(99_000, 15_000)
            .expect("sweep");
        let next = store_ota(&mut storage, 6, 99_000);
        storage
            .create_ota_rollout(
                OtaKind::PiOs,
                "pi-gateway",
                next.version,
                &next.sha256,
                &device_list(&["pi-gateway-01"]),
                99_000,
            )
            .expect("create rollout");
        assert!(matches!(
            storage.resume_ota_rollout(1, 99_001),
            Err(RolloutError::DeviceBusy(_))
        ));
        assert!(matches!(
            storage.resume_ota_rollout(9, 99_002),
            Err(RolloutError::UnknownRollout(9))
        ));
        assert_eq!(meta.version, 5);
    }

    #[test]
    fn a_cancelled_rollout_offers_nothing_and_can_be_created_again() {
        let dir = TempDir::new().expect("create temp dir");
        let (mut storage, meta) = one_device_rollout(&dir);
        let cancelled = storage.cancel_ota_rollout(1, 3_000).expect("cancel");
        assert_eq!(cancelled.state, RolloutState::Cancelled);
        assert_eq!(cancelled.updated_at_ms, 3_000);

        let polling = ota_report("pi-gateway-01", 1, DeviceState::Active, "healthy");
        let result = storage
            .record_ota_heartbeat(&polling, 4_000)
            .expect("heartbeat");
        assert_eq!(result.update, None);
        for error in [
            storage.cancel_ota_rollout(1, 5_000),
            storage.resume_ota_rollout(1, 5_000),
        ] {
            assert!(matches!(
                error,
                Err(RolloutError::WrongState(RolloutState::Cancelled))
            ));
        }

        let again = storage
            .create_ota_rollout(
                OtaKind::PiOs,
                "pi-gateway",
                meta.version,
                &meta.sha256,
                &device_list(&["pi-gateway-01"]),
                6_000,
            )
            .expect("create rollout");
        assert_eq!(again.id, 2);
    }

    #[test]
    fn version_5_store_keeps_its_rollouts() {
        let dir = TempDir::new().expect("create temp dir");
        let path = store_path(&dir);
        {
            let conn = Connection::open(&path).expect("create raw database");
            for &(_, sql) in MIGRATIONS.iter().take(5) {
                conn.execute_batch(sql).expect("apply older migration");
            }
            conn.pragma_update(None, "user_version", 5u32)
                .expect("set schema version 5");
            conn.execute(
                "INSERT INTO ota_packages
                     (sha256, kind, target, version, label, size, manifest_json, package, uploaded_at_ms)
                 VALUES (?1, 'pi-os', 'pi-gateway', 5, '0.5.0', 1, '{}', x'00', 1)",
                [ota_sha(5)],
            )
            .expect("insert package");
            conn.execute(
                "INSERT INTO ota_rollouts
                     (id, kind, target, version, sha256, state, canary_device, created_at_ms, updated_at_ms)
                 VALUES (7, 'pi-os', 'pi-gateway', 5, ?1, 'paused', 'pi-gateway-01', 1, 2)",
                [ota_sha(5)],
            )
            .expect("insert rollout");
            conn.execute(
                "INSERT INTO ota_rollout_devices
                     (rollout_id, device_id, position, state, detail, updated_at_ms)
                 VALUES (7, 'pi-gateway-01', 0, 'failed', 'x', 2)",
                [],
            )
            .expect("insert rollout device");
        }

        let mut storage = Storage::open(&path).expect("migrate store");
        assert_eq!(
            rollout_state(&storage),
            (RolloutState::Paused, RolloutDeviceState::Failed, "x".into())
        );
        let cancelled = storage.cancel_ota_rollout(7, 3).expect("cancel");
        assert_eq!(cancelled.devices.len(), 1);
        let broken: i64 = storage
            .conn
            .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
                row.get(0)
            })
            .expect("foreign key check");
        assert_eq!(broken, 0);
        // The device rows still refer to the rollouts, and ids are not reused.
        assert!(
            storage
                .conn
                .execute("DELETE FROM ota_rollouts WHERE id = 7", [])
                .is_err()
        );
        let next = storage
            .create_ota_rollout(
                OtaKind::PiOs,
                "pi-gateway",
                5,
                &ota_sha(5),
                &device_list(&["pi-gateway-01"]),
                4,
            )
            .expect("create rollout");
        assert_eq!(next.id, 8);
    }

    #[test]
    fn another_package_with_the_rollout_version_is_not_a_success() {
        let dir = TempDir::new().expect("create temp dir");
        let (mut storage, _) = one_device_rollout(&dir);
        let other = HeartbeatReport {
            installed_sha256: Some(ota_sha(77)),
            ..ota_report("pi-gateway-01", 5, DeviceState::Active, "activated")
        };
        storage
            .record_ota_heartbeat(&other, 3_000)
            .expect("heartbeat");
        assert_eq!(
            rollout_state(&storage),
            (
                RolloutState::Paused,
                RolloutDeviceState::Failed,
                "version_conflict".into()
            )
        );
    }

    #[test]
    fn delivery_ack_updates_device_and_rollout_without_an_offer() {
        let dir = TempDir::new().expect("create temp dir");
        let mut storage = Storage::open(store_path(&dir)).expect("open fresh store");
        let meta2 = store_ota(&mut storage, 2, 1_000);
        let devices = device_list(&["pi-gateway-01", "pi-gateway-02"]);
        let rollout = storage
            .create_ota_rollout(
                OtaKind::PiOs,
                "pi-gateway",
                2,
                &meta2.sha256,
                &devices,
                2_000,
            )
            .expect("create rollout");

        // Phone reports the canary installed the package (no direct heartbeat).
        let event = storage
            .record_ota_delivery_ack(
                &delivery_ack(
                    "pi-gateway-01",
                    &meta2,
                    DeliveryOutcome::Installed,
                    2,
                    "health check passed",
                ),
                3_000,
            )
            .expect("delivery ack");
        assert_eq!(event, None);
        let status = storage.ota_status(3_000, 15_000).expect("status");
        assert_eq!(status.devices.len(), 1);
        assert_eq!(status.devices[0].device_id, "pi-gateway-01");
        assert_eq!(status.devices[0].state, DeviceState::Active);
        assert_eq!(status.devices[0].installed_version, 2);
        assert_eq!(status.devices[0].installed_sha256, Some(ota_sha(2)));
        assert_eq!(status.devices[0].detail, "health check passed");
        assert_eq!(status.devices[0].last_heartbeat_at_ms, 3_000);
        assert_eq!(
            status.rollouts[0].devices[0].state,
            RolloutDeviceState::Active
        );
        assert_eq!(status.rollouts[0].state, RolloutState::InProgress);

        // Phone reports the non-canary installed: the rollout completes.
        let event = storage
            .record_ota_delivery_ack(
                &delivery_ack(
                    "pi-gateway-02",
                    &meta2,
                    DeliveryOutcome::Installed,
                    2,
                    "health check passed",
                ),
                4_000,
            )
            .expect("delivery ack");
        assert_eq!(
            event,
            Some(RolloutEvent::Completed {
                rollout_id: rollout.id,
                version: 2,
            })
        );
        let status = storage.ota_status(4_000, 15_000).expect("status");
        assert_eq!(status.rollouts[0].state, RolloutState::Completed);
        assert_eq!(
            status.rollouts[0].devices[1].state,
            RolloutDeviceState::Active
        );
        assert_eq!(status.devices[1].installed_version, 2);

        // A rolled_back ack on a new rollout pauses it and records the
        // restored active version from the report.
        let meta3 = store_ota(&mut storage, 3, 5_000);
        let rollout3 = storage
            .create_ota_rollout(
                OtaKind::PiOs,
                "pi-gateway",
                3,
                &meta3.sha256,
                &devices,
                5_000,
            )
            .expect("create v3 rollout");
        let event = storage
            .record_ota_delivery_ack(
                &delivery_ack(
                    "pi-gateway-01",
                    &meta3,
                    DeliveryOutcome::RolledBack,
                    2,
                    "health check failed",
                ),
                6_000,
            )
            .expect("delivery ack");
        assert_eq!(
            event,
            Some(RolloutEvent::Paused {
                rollout_id: rollout3.id,
                version: 3,
                device_id: "pi-gateway-01".into(),
                reason: PauseReason::RolledBack,
            })
        );
        let status = storage.ota_status(6_000, 15_000).expect("status");
        let device = status
            .devices
            .iter()
            .find(|device| device.device_id == "pi-gateway-01")
            .expect("device");
        assert_eq!(device.state, DeviceState::RolledBack);
        assert_eq!(device.installed_version, 2);
        assert_eq!(device.installed_sha256, Some(ota_sha(2)));
        assert_eq!(device.detail, "health check failed");
        // The delivery ack did not refresh the device's heartbeat timestamp.
        assert_eq!(device.last_heartbeat_at_ms, 3_000);
        let v3 = status
            .rollouts
            .iter()
            .find(|rollout| rollout.id == rollout3.id)
            .expect("v3 rollout");
        assert_eq!(v3.state, RolloutState::Paused);
        assert_eq!(v3.devices[0].state, RolloutDeviceState::RolledBack);

        // A failed ack pauses a rollout too.
        let meta4 = store_ota(&mut storage, 4, 7_000);
        let rollout4 = storage
            .create_ota_rollout(
                OtaKind::PiOs,
                "pi-gateway",
                4,
                &meta4.sha256,
                &device_list(&["pi-gateway-03"]),
                7_000,
            )
            .expect("create v4 rollout");
        let event = storage
            .record_ota_delivery_ack(
                &delivery_ack(
                    "pi-gateway-03",
                    &meta4,
                    DeliveryOutcome::Failed,
                    0,
                    "rejected:wrong_target",
                ),
                8_000,
            )
            .expect("delivery ack");
        assert_eq!(
            event,
            Some(RolloutEvent::Paused {
                rollout_id: rollout4.id,
                version: 4,
                device_id: "pi-gateway-03".into(),
                reason: PauseReason::Failed,
            })
        );
        let status = storage.ota_status(8_000, 15_000).expect("status");
        let v4 = status
            .rollouts
            .iter()
            .find(|rollout| rollout.id == rollout4.id)
            .expect("v4 rollout");
        assert_eq!(v4.state, RolloutState::Paused);
        assert_eq!(v4.devices[0].state, RolloutDeviceState::Failed);
    }

    #[test]
    fn stale_sweep_marks_pauses_and_recovers_devices() {
        let dir = TempDir::new().expect("create temp dir");
        let mut storage = Storage::open(store_path(&dir)).expect("open fresh store");
        let meta2 = store_ota(&mut storage, 2, 1_000);
        let devices = device_list(&["pi-gateway-01", "pi-gateway-02"]);
        let rollout = storage
            .create_ota_rollout(
                OtaKind::PiOs,
                "pi-gateway",
                2,
                &meta2.sha256,
                &devices,
                2_000,
            )
            .expect("create rollout");
        // Canary is offered, non-canary stays pending; both heartbeat at 3_000.
        storage
            .record_ota_heartbeat(
                &ota_report("pi-gateway-01", 1, DeviceState::Active, "healthy"),
                3_000,
            )
            .expect("canary heartbeat");
        storage
            .record_ota_heartbeat(
                &ota_report("pi-gateway-02", 1, DeviceState::Active, "healthy"),
                3_000,
            )
            .expect("non-canary heartbeat");

        // Exactly at the timeout boundary no device is stale yet.
        assert_eq!(
            storage
                .sweep_stale_heartbeats(18_000, 15_000)
                .expect("sweep"),
            Vec::<String>::new()
        );
        let status = storage.ota_status(18_000, 15_000).expect("status");
        assert!(
            status
                .devices
                .iter()
                .all(|device| device.heartbeat == HeartbeatHealth::Online)
        );
        assert_eq!(status.rollouts[0].state, RolloutState::InProgress);

        // One millisecond past the timeout both devices become stale and the
        // rollout pauses with detail heartbeat_stale on both device rows.
        assert_eq!(
            storage
                .sweep_stale_heartbeats(18_001, 15_000)
                .expect("sweep"),
            device_list(&["pi-gateway-01", "pi-gateway-02"])
        );
        let status = storage.ota_status(18_001, 15_000).expect("status");
        assert!(
            status
                .devices
                .iter()
                .all(|device| device.heartbeat == HeartbeatHealth::Stale)
        );
        let paused = &status.rollouts[0];
        assert_eq!(paused.id, rollout.id);
        assert_eq!(paused.state, RolloutState::Paused);
        assert_eq!(paused.updated_at_ms, 18_001);
        assert_eq!(paused.devices[0].detail, "heartbeat_stale");
        assert_eq!(paused.devices[1].detail, "heartbeat_stale");
        assert_eq!(paused.devices[0].state, RolloutDeviceState::InProgress);
        assert_eq!(paused.devices[1].state, RolloutDeviceState::Pending);

        // Already-marked devices are not reported again.
        assert_eq!(
            storage
                .sweep_stale_heartbeats(19_000, 15_000)
                .expect("sweep"),
            Vec::<String>::new()
        );

        // The next heartbeat clears the stale flag and reports recovery.
        let result = storage
            .record_ota_heartbeat(
                &ota_report("pi-gateway-01", 1, DeviceState::Active, "healthy"),
                20_000,
            )
            .expect("recovering heartbeat");
        assert!(result.recovered);
        assert_eq!(result.update, None);
        let status = storage.ota_status(20_000, 15_000).expect("status");
        let canary = status
            .devices
            .iter()
            .find(|device| device.device_id == "pi-gateway-01")
            .expect("canary");
        let other = status
            .devices
            .iter()
            .find(|device| device.device_id == "pi-gateway-02")
            .expect("other");
        assert_eq!(canary.heartbeat, HeartbeatHealth::Online);
        assert_eq!(other.heartbeat, HeartbeatHealth::Stale);
        // Paused rollouts stay paused after recovery.
        assert_eq!(status.rollouts[0].state, RolloutState::Paused);
        let result = storage
            .record_ota_heartbeat(
                &ota_report("pi-gateway-01", 1, DeviceState::Active, "healthy"),
                21_000,
            )
            .expect("healthy heartbeat");
        assert!(!result.recovered);

        // A stale device that later joins an in-progress rollout pauses it on
        // the next sweep even though it is not newly stale.
        let result = storage
            .record_ota_heartbeat(
                &ota_report("pi-gateway-03", 1, DeviceState::Active, "healthy"),
                22_000,
            )
            .expect("heartbeat");
        assert!(!result.recovered);
        assert_eq!(
            storage
                .sweep_stale_heartbeats(40_000, 15_000)
                .expect("sweep"),
            device_list(&["pi-gateway-01", "pi-gateway-03"])
        );
        let meta3 = store_ota(&mut storage, 3, 40_000);
        let late = storage
            .create_ota_rollout(
                OtaKind::PiOs,
                "pi-gateway",
                3,
                &meta3.sha256,
                &device_list(&["pi-gateway-03"]),
                41_000,
            )
            .expect("create rollout for stale device");
        assert_eq!(late.state, RolloutState::InProgress);
        assert_eq!(
            storage
                .sweep_stale_heartbeats(42_000, 15_000)
                .expect("sweep"),
            Vec::<String>::new()
        );
        let status = storage.ota_status(42_000, 15_000).expect("status");
        let late_status = status
            .rollouts
            .iter()
            .find(|rollout| rollout.id == late.id)
            .expect("late rollout");
        assert_eq!(late_status.state, RolloutState::Paused);
        assert_eq!(late_status.devices[0].detail, "heartbeat_stale");
        assert_eq!(late_status.updated_at_ms, 42_000);
    }

    #[test]
    fn ota_status_reports_packages_devices_and_rollout_states() {
        let dir = TempDir::new().expect("create temp dir");
        let mut storage = Storage::open(store_path(&dir)).expect("open fresh store");
        let meta = store_ota(&mut storage, 2, 1_000);
        let devices = device_list(&["pi-gateway-02", "pi-gateway-01"]);
        let rollout = storage
            .create_ota_rollout(
                OtaKind::PiOs,
                "pi-gateway",
                2,
                &meta.sha256,
                &devices,
                2_000,
            )
            .expect("create rollout");
        // pi-gateway-02 is the canary (first in the list).
        assert_eq!(rollout.canary_device, "pi-gateway-02");
        storage
            .record_ota_heartbeat(
                &ota_report("pi-gateway-02", 1, DeviceState::Active, "healthy"),
                3_000,
            )
            .expect("canary heartbeat");
        storage
            .record_ota_heartbeat(
                &ota_report("pi-gateway-01", 0, DeviceState::Idle, "idle"),
                4_000,
            )
            .expect("other heartbeat");

        let status = storage.ota_status(18_001, 15_000).expect("status");
        assert_eq!(status.packages, vec![meta.clone()]);
        // Devices are ordered by id; 01 is online, 02 is past the timeout.
        assert_eq!(status.devices.len(), 2);
        assert_eq!(status.devices[0].device_id, "pi-gateway-01");
        assert_eq!(status.devices[0].heartbeat, HeartbeatHealth::Online);
        assert_eq!(status.devices[0].last_heartbeat_at_ms, 4_000);
        assert_eq!(status.devices[1].device_id, "pi-gateway-02");
        assert_eq!(status.devices[1].heartbeat, HeartbeatHealth::Stale);
        assert_eq!(status.devices[1].last_heartbeat_at_ms, 3_000);
        // Rollout devices keep the requested order, not device-id order.
        assert_eq!(status.rollouts.len(), 1);
        assert_eq!(status.rollouts[0].id, rollout.id);
        assert_eq!(
            status.rollouts[0]
                .devices
                .iter()
                .map(|device| device.device_id.as_str())
                .collect::<Vec<_>>(),
            vec!["pi-gateway-02", "pi-gateway-01"]
        );
        assert_eq!(
            status.rollouts[0].devices[0].state,
            RolloutDeviceState::InProgress
        );
        assert_eq!(
            status.rollouts[0].devices[1].state,
            RolloutDeviceState::Pending
        );

        let status = storage.ota_status(19_001, 15_000).expect("status");
        assert_eq!(status.devices[0].heartbeat, HeartbeatHealth::Stale);
    }

    #[test]
    fn ota_state_survives_reopen() {
        let dir = TempDir::new().expect("create temp dir");
        let path = store_path(&dir);
        let (meta, rollout) = {
            let mut storage = Storage::open(&path).expect("open fresh store");
            let meta = store_ota(&mut storage, 2, 1_000);
            let devices = device_list(&["pi-gateway-01", "pi-gateway-02"]);
            let rollout = storage
                .create_ota_rollout(
                    OtaKind::PiOs,
                    "pi-gateway",
                    2,
                    &meta.sha256,
                    &devices,
                    2_000,
                )
                .expect("create rollout");
            let result = storage
                .record_ota_heartbeat(
                    &ota_report("pi-gateway-01", 1, DeviceState::Active, "healthy"),
                    3_000,
                )
                .expect("heartbeat");
            assert_eq!(result.update, Some(OtaUpdateOffer::from(&meta)));
            (meta, rollout)
        };

        let mut reopened = Storage::open(&path).expect("reopen store");
        assert_eq!(reopened.schema_version().expect("schema version"), 6);
        let package = reopened
            .ota_package(&meta.sha256)
            .expect("read")
            .expect("package");
        assert_eq!(package.meta, meta);
        assert_eq!(package.bytes, vec![2u8; 12]);
        let status = reopened.ota_status(3_000, 15_000).expect("status");
        assert_eq!(status.packages, vec![meta.clone()]);
        assert_eq!(status.devices.len(), 1);
        assert_eq!(status.devices[0].device_id, "pi-gateway-01");
        assert_eq!(status.rollouts.len(), 1);
        assert_eq!(status.rollouts[0].id, rollout.id);
        assert_eq!(status.rollouts[0].state, RolloutState::InProgress);
        assert_eq!(
            status.rollouts[0].devices[0].state,
            RolloutDeviceState::InProgress
        );
        assert_eq!(status.rollouts[0].devices[0].updated_at_ms, 3_000);
        assert_eq!(
            status.rollouts[0].devices[1].state,
            RolloutDeviceState::Pending
        );
        // The identical rollout request still reports Existing after reopen.
        match reopened.create_ota_rollout(
            OtaKind::PiOs,
            "pi-gateway",
            2,
            &meta.sha256,
            &device_list(&["pi-gateway-01", "pi-gateway-02"]),
            4_000,
        ) {
            Err(RolloutError::Existing(existing)) => assert_eq!(existing.id, rollout.id),
            other => panic!("expected Existing, got {other:?}"),
        }
        let result = reopened
            .record_ota_heartbeat(
                &ota_report("pi-gateway-01", 1, DeviceState::Activating, "activating"),
                4_000,
            )
            .expect("heartbeat");
        assert_eq!(result.update, None);
        let status = reopened.ota_status(4_000, 15_000).expect("status");
        assert_eq!(
            status.rollouts[0].devices[0].state,
            RolloutDeviceState::InProgress
        );
        assert_eq!(status.rollouts[0].devices[0].detail, "activating");
    }

    fn advisory(suffix: &str, detected_at_ms: i64) -> AdvisoryRecord {
        AdvisoryRecord {
            advisory_id: format!("advisory-temp-ewma-baseline-1-{suffix}"),
            model_id: "temp-ewma-baseline".to_string(),
            model_version: 1,
            model_sha256: ota_sha(0xab),
            node: NodeId([2; 16]),
            record: RecordId([suffix.len() as u8; 16]),
            detected_at_ms,
            score_milli_sigma: 4666,
            confidence: ConfidenceBand::Medium,
            routing: AdvisoryRouting::Advisory,
            detail: format!("EWMA advisory {suffix}"),
        }
    }

    #[test]
    fn advisory_migration_creates_tables_and_checks_at_the_newest_schema_version() {
        let dir = TempDir::new().expect("create temp dir");
        let storage = Storage::open(store_path(&dir)).expect("open fresh store");
        assert_eq!(storage.schema_version().expect("schema version"), 6);
        assert_eq!(storage.count_advisories().expect("count"), 0);
        assert!(
            storage
                .recent_advisories(10)
                .expect("advisories")
                .is_empty()
        );

        let tables: i64 = storage
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name = 'advisories'",
                [],
                |row| row.get(0),
            )
            .expect("table lookup");
        assert_eq!(tables, 1);
        let indexes: i64 = storage
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'index' AND name = 'advisories_detected_at'",
                [],
                |row| row.get(0),
            )
            .expect("index lookup");
        assert_eq!(indexes, 1);

        // Every column constraint from §4.6.1 is enforced.
        let insert = |advisory_id: &str,
                      model_version: i64,
                      sha256: &str,
                      node_id: &[u8],
                      record_id: &[u8],
                      score: i64,
                      confidence: &str,
                      routing: &str| {
            storage.conn.execute(
                "INSERT INTO advisories
                     (advisory_id, model_id, model_version, model_sha256, node_id,
                      record_id, detected_at_ms, score_milli_sigma, confidence,
                      routing, detail)
                 VALUES (?1, 'model', ?2, ?3, ?4, ?5, 1, ?6, ?7, ?8, 'detail')",
                params![
                    advisory_id,
                    model_version,
                    sha256,
                    node_id,
                    record_id,
                    score,
                    confidence,
                    routing,
                ],
            )
        };
        let sha = ota_sha(1);
        let node = [1u8; 16];
        let record = [2u8; 16];
        assert!(insert("a-ok", 1, &sha, &node, &record, 0, "high", "advisory").is_ok());
        assert!(
            insert(
                "a-zero-version",
                0,
                &sha,
                &node,
                &record,
                0,
                "high",
                "advisory"
            )
            .is_err()
        );
        assert!(
            insert(
                "a-short-sha",
                1,
                "short",
                &node,
                &record,
                0,
                "high",
                "advisory"
            )
            .is_err()
        );
        assert!(
            insert(
                "a-short-node",
                1,
                &sha,
                &[1u8; 15],
                &record,
                0,
                "high",
                "advisory"
            )
            .is_err()
        );
        assert!(
            insert(
                "a-short-record",
                1,
                &sha,
                &node,
                &[2u8; 15],
                0,
                "high",
                "advisory"
            )
            .is_err()
        );
        assert!(
            insert(
                "a-negative-score",
                1,
                &sha,
                &node,
                &record,
                -1,
                "high",
                "advisory"
            )
            .is_err()
        );
        assert!(
            insert(
                "a-bad-confidence",
                1,
                &sha,
                &node,
                &record,
                0,
                "other",
                "advisory"
            )
            .is_err()
        );
        assert!(insert("a-bad-routing", 1, &sha, &node, &record, 0, "high", "other").is_err());
        // advisory_id is unique.
        assert!(insert("a-ok", 1, &sha, &node, &record, 0, "high", "advisory").is_err());
    }

    #[test]
    fn version_4_store_gains_advisories_and_keeps_existing_data() {
        let dir = TempDir::new().expect("create temp dir");
        let path = store_path(&dir);
        {
            let conn = Connection::open(&path).expect("create raw database");
            for &(_, sql) in MIGRATIONS.iter().take(4) {
                conn.execute_batch(sql).expect("apply older migration");
            }
            conn.pragma_update(None, "user_version", 4u32)
                .expect("set schema version 4");
            conn.execute(
                "INSERT INTO readings (node_id, record_id, temperature_centi_c, received_at_ms)
                 VALUES (?1, ?2, 2150, 1000)",
                params![[1u8; 16], [1u8; 16]],
            )
            .expect("insert reading");
        }

        let mut storage = Storage::open(&path).expect("migrate store");
        assert_eq!(storage.schema_version().expect("schema version"), 6);
        assert_eq!(storage.count().expect("count"), 1);
        assert_eq!(storage.count_advisories().expect("count"), 0);
        let stored = advisory("0004", 10);
        assert!(storage.record_advisory(&stored).expect("record"));
        assert_eq!(
            storage.recent_advisories(10).expect("advisories"),
            vec![stored]
        );
    }

    #[test]
    fn advisories_are_stored_once_ordered_and_counted() {
        let dir = TempDir::new().expect("create temp dir");
        let mut storage = Storage::open(store_path(&dir)).expect("open fresh store");
        let mut first = advisory("0001", 30);
        first.confidence = ConfidenceBand::High;
        first.routing = AdvisoryRouting::Advisory;
        let mut second = advisory("0002", 10);
        second.confidence = ConfidenceBand::Low;
        second.routing = AdvisoryRouting::NeedsHumanInspection;
        let mut third = advisory("0003", 20);
        third.confidence = ConfidenceBand::Medium;
        third.score_milli_sigma = 0;

        assert!(storage.record_advisory(&first).expect("first"));
        let mut duplicate = first.clone();
        duplicate.detail = "changed".to_string();
        duplicate.confidence = ConfidenceBand::Low;
        assert!(!storage.record_advisory(&duplicate).expect("duplicate"));
        assert!(storage.record_advisory(&second).expect("second"));
        assert!(storage.record_advisory(&third).expect("third"));

        assert_eq!(storage.count_advisories().expect("count"), 3);
        // Oldest first by insertion order (matching GET /advisories), not by
        // detected_at_ms.
        assert_eq!(
            storage.recent_advisories(10).expect("advisories"),
            vec![first.clone(), second.clone(), third.clone()]
        );
        assert_eq!(
            storage.recent_advisories(2).expect("advisories"),
            vec![second, third]
        );
        assert!(storage.recent_advisories(0).expect("advisories").is_empty());
    }

    #[test]
    fn advisory_cap_evicts_oldest_rows_by_id() {
        let dir = TempDir::new().expect("create temp dir");
        let mut storage = Storage::open(store_path(&dir)).expect("open fresh store");
        let first = advisory("0001", 500);
        let second = advisory("0002", 100);
        let third = advisory("0003", 300);
        let fourth = advisory("0004", 400);
        let fifth = advisory("0005", 200);

        assert!(
            storage
                .record_advisory_capped(&first, Some(3))
                .expect("first")
        );
        assert!(
            storage
                .record_advisory_capped(&second, Some(3))
                .expect("second")
        );
        assert!(
            storage
                .record_advisory_capped(&third, Some(3))
                .expect("third")
        );
        assert_eq!(storage.count_advisories().expect("count"), 3);
        assert!(
            storage
                .record_advisory_capped(&fourth, Some(3))
                .expect("fourth")
        );
        assert!(
            storage
                .record_advisory_capped(&fifth, Some(3))
                .expect("fifth")
        );

        assert_eq!(storage.count_advisories().expect("count"), 3);
        assert_eq!(
            storage.recent_advisories(10).expect("advisories"),
            vec![third.clone(), fourth.clone(), fifth.clone()]
        );

        // A duplicate at the cap changes nothing and evicts nothing, even when
        // the requested cap is smaller than the current row count.
        let mut duplicate = third.clone();
        duplicate.detail = "duplicate".to_string();
        assert!(
            !storage
                .record_advisory_capped(&duplicate, Some(1))
                .expect("duplicate")
        );
        assert_eq!(storage.count_advisories().expect("count"), 3);
        assert_eq!(
            storage.recent_advisories(10).expect("advisories"),
            vec![third, fourth, fifth]
        );
    }

    #[test]
    fn readings_cap_evicts_oldest_and_duplicates_evict_nothing() {
        let dir = TempDir::new().expect("create temp dir");
        let mut storage = Storage::open(store_path(&dir)).expect("open fresh store");
        for index in 1..=5u8 {
            assert_eq!(
                storage
                    .ingest_capped(
                        reading(1, index, 2_000 + i16::from(index)),
                        i64::from(index),
                        Some(3),
                    )
                    .expect("ingest"),
                IngestOutcome::Inserted
            );
        }
        let retained = vec![
            reading(1, 3, 2_003),
            reading(1, 4, 2_004),
            reading(1, 5, 2_005),
        ];
        assert_eq!(storage.count().expect("count"), 3);
        assert_eq!(storage.recent(10).expect("recent"), retained);

        // A duplicate does not evict, even when the cap is below the current
        // count.
        assert_eq!(
            storage
                .ingest_capped(reading(1, 4, 9_999), 9_000, Some(1))
                .expect("duplicate"),
            IngestOutcome::Duplicate
        );
        assert_eq!(storage.count().expect("count"), 3);
        assert_eq!(storage.recent(10).expect("recent"), retained);

        // `ingest` and `ingest_capped(..., None)` keep every row.
        for index in 6..=7u8 {
            assert_eq!(
                storage
                    .ingest(reading(1, index, 2_000 + i16::from(index)), 9_000)
                    .expect("ingest"),
                IngestOutcome::Inserted
            );
            assert_eq!(
                storage
                    .ingest_capped(reading(2, index, 2_000 + i16::from(index)), 9_000, None)
                    .expect("ingest"),
                IngestOutcome::Inserted
            );
        }
        assert_eq!(storage.count().expect("count"), 7);

        // A lower cap applies from the next new reading on.
        storage
            .ingest_capped(reading(3, 1, 2_000), 9_000, Some(2))
            .expect("ingest");
        assert_eq!(storage.count().expect("count"), 2);
        storage
            .ingest_capped(reading(3, 2, 2_000), 9_000, Some(2))
            .expect("ingest");
        assert_eq!(storage.count().expect("count"), 2);
    }

    #[test]
    fn advisories_survive_reopen() {
        let dir = TempDir::new().expect("create temp dir");
        let path = store_path(&dir);
        let first = advisory("0001", 10);
        let second = advisory("0002", 20);
        let third = advisory("0003", 30);
        {
            let mut storage = Storage::open(&path).expect("open fresh store");
            assert!(
                storage
                    .record_advisory_capped(&first, Some(2))
                    .expect("first")
            );
            assert!(
                storage
                    .record_advisory_capped(&second, Some(2))
                    .expect("second")
            );
            assert!(
                storage
                    .record_advisory_capped(&third, Some(2))
                    .expect("third")
            );
            assert_eq!(storage.schema_version().expect("schema version"), 6);
        }

        let mut reopened = Storage::open(&path).expect("reopen store");
        assert_eq!(reopened.schema_version().expect("schema version"), 6);
        assert_eq!(reopened.count_advisories().expect("count"), 2);
        assert_eq!(
            reopened.recent_advisories(10).expect("advisories"),
            vec![second, third.clone()]
        );
        assert!(!reopened.record_advisory(&third).expect("duplicate"));
        assert_eq!(reopened.count_advisories().expect("count"), 2);
    }

    #[test]
    fn advisory_enums_round_trip_their_sqlite_strings() {
        for band in [
            ConfidenceBand::High,
            ConfidenceBand::Medium,
            ConfidenceBand::Low,
        ] {
            assert_eq!(band.to_string(), band.as_str());
            assert_eq!(
                band.as_str().parse::<ConfidenceBand>().expect("parse"),
                band
            );
        }
        assert_eq!(
            "other".parse::<ConfidenceBand>(),
            Err("unknown confidence band \"other\"".to_string())
        );
        for routing in [
            AdvisoryRouting::Advisory,
            AdvisoryRouting::NeedsHumanInspection,
        ] {
            assert_eq!(routing.to_string(), routing.as_str());
            assert_eq!(
                routing.as_str().parse::<AdvisoryRouting>().expect("parse"),
                routing
            );
        }
        assert_eq!(
            "other".parse::<AdvisoryRouting>(),
            Err("unknown advisory routing \"other\"".to_string())
        );
    }
}
