//! Durable local store for `mobile-gateway` (M3-4).
//!
//! One embedded Turso database holding:
//!
//! * `records` — the pending telemetry queue plus acked local history, keyed
//!   by the source-assigned 16-byte `node_id`/`record_id` pair
//!   (`UNIQUE (node_id, record_id)`);
//! * `config_requests` — queued config requests and their terminal state;
//! * `config_state` — the latest known desired and applied config per node.
//!
//! Schema version 1 is recorded in `PRAGMA user_version`. A pending row cap
//! and payload-byte cap evict the oldest pending rows by `seq` in the same
//! transaction as a new insert; acked rows stay as bounded local history
//! trimmed by their own row and byte caps. At startup the store trims history
//! and compacts the file with `VACUUM` when it exceeds
//! `4 * live_payload_bytes + COMPACT_SLACK_BYTES`.
//!
//! The store is complete and unit-tested here; the `mobile-gateway` binary
//! wires it into Zenoh ingest and upload in M3-5.

use std::error::Error;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use turso::{Builder, Connection, Database};
use wire_protocol::{NodeId, Reading, RecordId};

/// Schema version recorded in `PRAGMA user_version`.
pub const SCHEMA_VERSION: u32 = 1;

/// Default cap on pending rows (`--store-max-rows`).
pub const DEFAULT_STORE_MAX_ROWS: usize = 10_000;
/// Default cap on pending payload bytes (`--store-max-bytes`).
pub const DEFAULT_STORE_MAX_BYTES: usize = 16 * 1024 * 1024;
/// Default cap on acked history rows (`--history-max-rows`).
pub const DEFAULT_HISTORY_MAX_ROWS: usize = 2_000;
/// Default cap on acked history payload bytes (`--history-max-bytes`).
pub const DEFAULT_HISTORY_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Startup compaction slack: the store is compacted when the file length
/// exceeds `4 * live_payload_bytes + COMPACT_SLACK_BYTES`.
pub const COMPACT_SLACK_BYTES: u64 = 65_536;

/// Sink for store log lines; production writes each line to stderr.
pub type Logger = Arc<dyn Fn(&str) + Send + Sync>;

/// Schema version 1 exactly as specified by the M3 mobile-gateway plan.
const CREATE_SCHEMA_SQL: &str = "\
CREATE TABLE IF NOT EXISTS records (
    seq                  INTEGER PRIMARY KEY AUTOINCREMENT,
    node_id              BLOB    NOT NULL CHECK (length(node_id) = 16),
    record_id            BLOB    NOT NULL CHECK (length(record_id) = 16),
    payload              BLOB    NOT NULL,
    temperature_centi_c  INTEGER NOT NULL,
    received_at_ms       INTEGER NOT NULL,
    committed_at_ms      INTEGER NOT NULL,
    acked_at_ms          INTEGER,
    UNIQUE (node_id, record_id)
);
CREATE TABLE IF NOT EXISTS config_requests (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    node_id       BLOB    NOT NULL CHECK (length(node_id) = 16),
    base_revision INTEGER NOT NULL CHECK (base_revision >= 0),
    revision      INTEGER NOT NULL CHECK (revision > 0),
    interval_ms   INTEGER NOT NULL CHECK (interval_ms > 0),
    state         TEXT    NOT NULL CHECK (state IN ('pending','accepted','rejected_stale','invalid')),
    detail        TEXT    NOT NULL,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS config_state (
    node_id             BLOB    PRIMARY KEY CHECK (length(node_id) = 16),
    desired_revision    INTEGER,
    desired_interval_ms INTEGER,
    applied_revision    INTEGER,
    applied_interval_ms INTEGER,
    updated_at_ms       INTEGER NOT NULL
)";

/// Capacity caps enforced by a [`Store`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoreCaps {
    /// Maximum pending rows (`acked_at_ms IS NULL`).
    pub max_pending_rows: usize,
    /// Maximum payload bytes across pending rows.
    pub max_pending_bytes: usize,
    /// Maximum acked history rows (`acked_at_ms IS NOT NULL`).
    pub max_history_rows: usize,
    /// Maximum payload bytes across acked history rows.
    pub max_history_bytes: usize,
}

impl Default for StoreCaps {
    fn default() -> Self {
        Self {
            max_pending_rows: DEFAULT_STORE_MAX_ROWS,
            max_pending_bytes: DEFAULT_STORE_MAX_BYTES,
            max_history_rows: DEFAULT_HISTORY_MAX_ROWS,
            max_history_bytes: DEFAULT_HISTORY_MAX_BYTES,
        }
    }
}

/// Outcome of a [`Store::commit`] call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitOutcome {
    /// The row was inserted as a new pending record.
    Stored {
        /// Oldest pending rows evicted in the same transaction to keep the
        /// pending queue within `max_pending_rows` and `max_pending_bytes`, in
        /// eviction order.
        evicted: Vec<EvictedRow>,
    },
    /// A row with the same `(node_id, record_id)` already existed; the
    /// original row, payload, value, and timestamps were kept and nothing was
    /// evicted.
    Duplicate,
    /// The new payload alone exceeds `max_pending_bytes`; the row was deleted
    /// in the same transaction and nothing was stored or evicted.
    Rejected {
        /// Size of the rejected payload in bytes.
        payload_bytes: usize,
        /// Configured pending payload-byte cap.
        max_bytes: usize,
    },
}

/// Capacity cap that caused a pending-row eviction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvictionReason {
    /// The pending row cap (`COUNT(pending) <= max_pending_rows`) was
    /// exceeded.
    MaxRows,
    /// The pending payload-byte cap
    /// (`SUM(length(payload)) <= max_pending_bytes`) was exceeded.
    MaxBytes,
}

/// Identity and cause of a pending row evicted to keep the queue within its
/// caps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EvictedRow {
    /// Node that originated the evicted record.
    pub node_id: [u8; 16],
    /// Source-assigned record ID of the evicted record.
    pub record_id: [u8; 16],
    /// Cap whose enforcement evicted this row.
    pub reason: EvictionReason,
}

/// One stored `records` row, pending or acked history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordRow {
    /// Insertion sequence; pending rows are ordered and evicted by `seq`.
    pub seq: i64,
    /// Node that originated the record.
    pub node_id: [u8; 16],
    /// Source-assigned record ID.
    pub record_id: [u8; 16],
    /// Exact version-1 telemetry frame bytes to upload unchanged.
    pub payload: Vec<u8>,
    /// Temperature in hundredths of a degree Celsius decoded from the frame.
    pub temperature_centi_c: i16,
    /// Gateway UTC wall clock when the sample arrived, in Unix milliseconds.
    pub received_at_ms: i64,
    /// Gateway UTC wall clock just before the insert committed, in Unix
    /// milliseconds.
    pub committed_at_ms: i64,
    /// Gateway UTC wall clock when the fleet server acknowledged the record,
    /// or `None` while the row is pending.
    pub acked_at_ms: Option<i64>,
}

/// Lifecycle state of a queued config request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigRequestState {
    /// Queued locally and waiting to be submitted to the fleet server.
    Pending,
    /// Accepted by the fleet server and published as desired config.
    Accepted,
    /// Rejected by the fleet server because the base revision was stale.
    RejectedStale,
    /// Rejected by the fleet server as invalid.
    Invalid,
}

impl ConfigRequestState {
    /// Returns the state string stored in `config_requests.state`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Accepted => "accepted",
            Self::RejectedStale => "rejected_stale",
            Self::Invalid => "invalid",
        }
    }
}

fn parse_config_request_state(value: &str) -> Option<ConfigRequestState> {
    match value {
        "pending" => Some(ConfigRequestState::Pending),
        "accepted" => Some(ConfigRequestState::Accepted),
        "rejected_stale" => Some(ConfigRequestState::RejectedStale),
        "invalid" => Some(ConfigRequestState::Invalid),
        _ => None,
    }
}

/// One `config_requests` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigRequestRow {
    /// Row identifier, increasing in insertion order.
    pub id: i64,
    /// Node the config request targets.
    pub node_id: [u8; 16],
    /// Desired revision the request was based on.
    pub base_revision: i64,
    /// Requested revision; always greater than zero.
    pub revision: i64,
    /// Requested reporting interval in milliseconds.
    pub interval_ms: i64,
    /// Lifecycle state; terminal states are immutable.
    pub state: ConfigRequestState,
    /// Server-provided detail for a terminal state, empty while pending.
    pub detail: String,
    /// When the request was queued, in Unix milliseconds.
    pub created_at_ms: i64,
    /// When the request last changed state, in Unix milliseconds.
    pub updated_at_ms: i64,
}

/// One `config_state` row: the latest known desired and applied config for a
/// node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigStateRow {
    /// Node the cached config belongs to.
    pub node_id: [u8; 16],
    /// Latest known desired revision, if any.
    pub desired_revision: Option<i64>,
    /// Latest known desired reporting interval in milliseconds, if any.
    pub desired_interval_ms: Option<i64>,
    /// Latest node-confirmed applied revision, if any.
    pub applied_revision: Option<i64>,
    /// Latest node-confirmed applied reporting interval in milliseconds, if
    /// any.
    pub applied_interval_ms: Option<i64>,
    /// When this row was last updated, in Unix milliseconds.
    pub updated_at_ms: i64,
}

/// Aggregate counters and timestamps reported by `GET /api/status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordStats {
    /// Rows still waiting for upload (`acked_at_ms IS NULL`).
    pub pending: usize,
    /// Acked rows retained as local history.
    pub uploaded: usize,
    /// All retained rows (pending plus uploaded history).
    pub history: usize,
    /// Latest `received_at_ms`, or `None` when no rows are retained.
    pub last_received_at_ms: Option<i64>,
    /// Latest `acked_at_ms`, or `None` when no row has been acked.
    pub last_ack_at_ms: Option<i64>,
}

/// Error returned by [`Store`] operations.
///
/// Every variant's [`fmt::Display`] output names the store path.
#[derive(Debug)]
pub enum StoreError {
    /// The store file's parent directory does not exist.
    MissingParent {
        /// Store file that was requested.
        path: PathBuf,
        /// Parent directory that is missing or is not a directory.
        parent: PathBuf,
    },
    /// The store path cannot be represented as UTF-8 for the Turso builder.
    NonUtf8Path {
        /// Store file that was requested.
        path: PathBuf,
    },
    /// A capacity cap is zero; every cap must be greater than zero.
    InvalidCap {
        /// Store file that was requested.
        path: PathBuf,
        /// Name of the rejected cap.
        cap: &'static str,
        /// Rejected cap value.
        value: usize,
    },
    /// Turso could not open or create the database file.
    Open {
        /// Store file that was requested.
        path: PathBuf,
        /// Underlying Turso error.
        source: turso::Error,
    },
    /// The database file uses a schema version newer than this binary knows.
    UnsupportedSchema {
        /// Store file that was opened.
        path: PathBuf,
        /// Schema version stored in `PRAGMA user_version`.
        found: u32,
        /// Highest schema version compiled into this binary.
        supported: u32,
    },
    /// A stored row did not have the expected column type or shape.
    CorruptRow {
        /// Store file that was opened.
        path: PathBuf,
        /// Column or pragma whose value was invalid.
        column: &'static str,
    },
    /// A SQL statement failed.
    Sqlite {
        /// Store file the statement targeted.
        path: PathBuf,
        /// Underlying Turso error.
        source: turso::Error,
    },
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingParent { path, parent } => write!(
                f,
                "failed to open store at {}: parent directory {} does not exist",
                path.display(),
                parent.display()
            ),
            Self::NonUtf8Path { path } => write!(
                f,
                "failed to open store at {}: path is not valid UTF-8",
                path.display()
            ),
            Self::InvalidCap { path, cap, value } => write!(
                f,
                "store at {} requires {cap} greater than zero, got {value}",
                path.display()
            ),
            Self::Open { path, source } => {
                write!(f, "failed to open store at {}: {source}", path.display())
            }
            Self::UnsupportedSchema {
                path,
                found,
                supported,
            } => write!(
                f,
                "store at {} has schema version {found}, newer than the supported version {supported}",
                path.display()
            ),
            Self::CorruptRow { path, column } => write!(
                f,
                "store at {} has an invalid {column} value",
                path.display()
            ),
            Self::Sqlite { path, source } => {
                write!(f, "store operation at {} failed: {source}", path.display())
            }
        }
    }
}

impl Error for StoreError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Open { source, .. } | Self::Sqlite { source, .. } => Some(source),
            Self::MissingParent { .. }
            | Self::NonUtf8Path { .. }
            | Self::InvalidCap { .. }
            | Self::UnsupportedSchema { .. }
            | Self::CorruptRow { .. } => None,
        }
    }
}

/// A durable local store on one embedded Turso database file.
///
/// One value owns the database handle and connection. Callers keep the store
/// on a single task; no locking is needed.
pub struct Store {
    _db: Database,
    conn: Connection,
    path: PathBuf,
    caps: StoreCaps,
    log: Logger,
}

impl Store {
    /// Opens or creates the store at `path` with the given `caps`, logging
    /// store events to `log`.
    ///
    /// The schema is created idempotently and `PRAGMA user_version` is set to
    /// [`SCHEMA_VERSION`]. A file whose `user_version` is greater than
    /// [`SCHEMA_VERSION`] is rejected. Every cap must be greater than zero.
    /// Turso's experimental vacuum feature is enabled so startup compaction
    /// can reclaim freed pages.
    ///
    /// At startup the store trims acked history to the history caps and then
    /// compacts the file when its length exceeds
    /// `4 * live_payload_bytes + COMPACT_SLACK_BYTES`, logging
    /// `Trimmed local history rows=<k> bytes=<b>` and
    /// `Compacted store <path> from <before> to <after> bytes` when they run.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidCap`] when a cap is zero,
    /// [`StoreError::MissingParent`] when the parent directory does not exist,
    /// [`StoreError::NonUtf8Path`] when the path is not valid UTF-8,
    /// [`StoreError::Open`] when Turso cannot open or create the file,
    /// [`StoreError::UnsupportedSchema`] when `user_version` is newer than
    /// this binary supports, and [`StoreError::Sqlite`] when schema setup,
    /// history trimming, or compaction fails.
    pub async fn open(
        path: impl AsRef<Path>,
        caps: StoreCaps,
        log: Logger,
    ) -> Result<Self, StoreError> {
        let path = path.as_ref().to_path_buf();
        validate_caps(&path, caps)?;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
            && !parent.is_dir()
        {
            return Err(StoreError::MissingParent {
                parent: parent.to_path_buf(),
                path,
            });
        }
        let Some(path_str) = path.to_str() else {
            return Err(StoreError::NonUtf8Path { path });
        };
        let db = Builder::new_local(path_str)
            .experimental_vacuum(true)
            .build()
            .await
            .map_err(|source| StoreError::Open {
                path: path.clone(),
                source,
            })?;
        let conn = db.connect().map_err(|source| StoreError::Open {
            path: path.clone(),
            source,
        })?;
        let mut store = Self {
            _db: db,
            conn,
            path,
            caps,
            log,
        };
        store.initialize().await?;
        let (trimmed_rows, trimmed_bytes) =
            trim_history_conn(&store.conn, &store.path, store.caps).await?;
        if trimmed_rows > 0 {
            store.log_trim(trimmed_rows, trimmed_bytes);
        }
        store.compact_if_wasteful().await?;
        Ok(store)
    }

    async fn initialize(&self) -> Result<(), StoreError> {
        let version = self.schema_version().await?;
        if version > SCHEMA_VERSION {
            return Err(StoreError::UnsupportedSchema {
                path: self.path.clone(),
                found: version,
                supported: SCHEMA_VERSION,
            });
        }
        self.conn
            .execute_batch(CREATE_SCHEMA_SQL)
            .await
            .map_err(|source| self.sqlite_error(source))?;
        if version < SCHEMA_VERSION {
            self.conn
                .execute(format!("PRAGMA user_version = {SCHEMA_VERSION}"), ())
                .await
                .map_err(|source| self.sqlite_error(source))?;
        }
        Ok(())
    }

    /// Returns the store file path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the configured capacity caps.
    pub fn caps(&self) -> StoreCaps {
        self.caps
    }

    /// Returns the schema version stored in `PRAGMA user_version`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the pragma cannot be read or
    /// [`StoreError::CorruptRow`] when its value is not an unsigned integer.
    pub async fn schema_version(&self) -> Result<u32, StoreError> {
        let mut rows = self
            .conn
            .query("PRAGMA user_version", ())
            .await
            .map_err(|source| self.sqlite_error(source))?;
        let row = rows
            .next()
            .await
            .map_err(|source| self.sqlite_error(source))?;
        let Some(row) = row else {
            return Err(StoreError::CorruptRow {
                path: self.path.clone(),
                column: "user_version",
            });
        };
        let value = row
            .get_value(0)
            .map_err(|source| self.sqlite_error(source))?;
        let version = value
            .as_integer()
            .copied()
            .ok_or_else(|| StoreError::CorruptRow {
                path: self.path.clone(),
                column: "user_version",
            })?;
        u32::try_from(version).map_err(|_| StoreError::CorruptRow {
            path: self.path.clone(),
            column: "user_version",
        })
    }

    /// Commits one telemetry record to the pending queue in a single
    /// transaction.
    ///
    /// `INSERT OR IGNORE` makes the insert idempotent on `(node_id,
    /// record_id)`: a duplicate keeps the original row, payload, value, and
    /// timestamps and returns [`CommitOutcome::Duplicate`] without evicting
    /// anything. A payload larger than `max_pending_bytes` is deleted in the
    /// same transaction and returned as [`CommitOutcome::Rejected`] without
    /// storing or evicting anything. When the new row would push the pending
    /// queue past `max_pending_rows` or the pending payload total past
    /// `max_pending_bytes`, the oldest pending rows by `seq` are deleted in
    /// the same transaction until both caps hold and returned in eviction
    /// order with the cap that caused each eviction. Each eviction and
    /// rejection is logged after the transaction commits.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the transaction fails or
    /// [`StoreError::CorruptRow`] when a count, byte total, or stored column
    /// cannot be read.
    pub async fn commit(
        &mut self,
        node_id: &[u8; 16],
        record_id: &[u8; 16],
        payload: &[u8],
        temperature_centi_c: i16,
        received_at_ms: i64,
        committed_at_ms: i64,
    ) -> Result<CommitOutcome, StoreError> {
        let path = &self.path;
        let max_rows = i64::try_from(self.caps.max_pending_rows).unwrap_or(i64::MAX);
        let max_bytes = i64::try_from(self.caps.max_pending_bytes).unwrap_or(i64::MAX);
        let tx = self
            .conn
            .transaction()
            .await
            .map_err(|source| sqlite_error(path, source))?;
        let inserted = tx
            .execute(
                "INSERT OR IGNORE INTO records \
                 (node_id, record_id, payload, temperature_centi_c, received_at_ms, committed_at_ms) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                (
                    node_id.to_vec(),
                    record_id.to_vec(),
                    payload.to_vec(),
                    temperature_centi_c,
                    received_at_ms,
                    committed_at_ms,
                ),
            )
            .await
            .map_err(|source| sqlite_error(path, source))?;
        if inserted == 0 {
            tx.commit()
                .await
                .map_err(|source| sqlite_error(path, source))?;
            return Ok(CommitOutcome::Duplicate);
        }
        let payload_bytes = payload.len();
        if payload_bytes > self.caps.max_pending_bytes {
            tx.execute(
                "DELETE FROM records WHERE node_id = ?1 AND record_id = ?2",
                (node_id.to_vec(), record_id.to_vec()),
            )
            .await
            .map_err(|source| sqlite_error(path, source))?;
            tx.commit()
                .await
                .map_err(|source| sqlite_error(path, source))?;
            (self.log)(&format!(
                "Store rejected node={} record={}: payload {payload_bytes} bytes exceeds max_bytes={}",
                encode_hex(node_id),
                encode_hex(record_id),
                self.caps.max_pending_bytes
            ));
            return Ok(CommitOutcome::Rejected {
                payload_bytes,
                max_bytes: self.caps.max_pending_bytes,
            });
        }
        let mut evicted = Vec::new();
        let count = pending_count_conn(&tx, path).await?;
        if count > max_rows {
            evict_oldest_pending(
                &tx,
                path,
                count - max_rows,
                EvictionReason::MaxRows,
                &mut evicted,
            )
            .await?;
        }
        evict_pending_for_bytes(&tx, path, max_bytes, &mut evicted).await?;
        tx.commit()
            .await
            .map_err(|source| sqlite_error(path, source))?;
        for row in &evicted {
            let cap = match row.reason {
                EvictionReason::MaxRows => format!("store max_rows={}", self.caps.max_pending_rows),
                EvictionReason::MaxBytes => {
                    format!("store max_bytes={}", self.caps.max_pending_bytes)
                }
            };
            (self.log)(&format!(
                "Evicted oldest pending node={} record={} ({cap})",
                encode_hex(&row.node_id),
                encode_hex(&row.record_id)
            ));
        }
        Ok(CommitOutcome::Stored { evicted })
    }

    /// Marks the pending row keyed by `(node_id, record_id)` acked at
    /// `acked_at_ms` and trims acked history to the history caps.
    ///
    /// The row stays in `records` as local history. An ack for an unknown or
    /// already-acked row is a no-op: the first `acked_at_ms` wins and the call
    /// returns `false`. Returns `true` when a pending row was acked. When the
    /// ack (or the existing history) exceeds `max_history_rows` or
    /// `max_history_bytes`, the oldest acked rows by `(acked_at_ms, seq)` are
    /// deleted in the same transaction, never touching pending rows, and one
    /// `Trimmed local history rows=<k> bytes=<b>` line is logged.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the transaction fails or
    /// [`StoreError::CorruptRow`] when a count, byte total, or stored column
    /// cannot be read.
    pub async fn ack(
        &mut self,
        node_id: &[u8; 16],
        record_id: &[u8; 16],
        acked_at_ms: i64,
    ) -> Result<bool, StoreError> {
        let tx = self
            .conn
            .transaction()
            .await
            .map_err(|source| sqlite_error(&self.path, source))?;
        let updated = tx
            .execute(
                "UPDATE records SET acked_at_ms = ?1 \
                 WHERE node_id = ?2 AND record_id = ?3 AND acked_at_ms IS NULL",
                (acked_at_ms, node_id.to_vec(), record_id.to_vec()),
            )
            .await
            .map_err(|source| sqlite_error(&self.path, source))?;
        let (trimmed_rows, trimmed_bytes) = trim_history_conn(&tx, &self.path, self.caps).await?;
        tx.commit()
            .await
            .map_err(|source| sqlite_error(&self.path, source))?;
        if trimmed_rows > 0 {
            self.log_trim(trimmed_rows, trimmed_bytes);
        }
        Ok(updated > 0)
    }

    /// Trims acked history to the history caps, never touching pending rows.
    ///
    /// Deletes the oldest acked rows by `(acked_at_ms, seq)` until
    /// `COUNT(acked) <= max_history_rows` and
    /// `SUM(length(payload)) <= max_history_bytes`, logging one
    /// `Trimmed local history rows=<k> bytes=<b>` line when rows are deleted.
    /// Returns the rows and payload bytes trimmed.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the transaction fails or
    /// [`StoreError::CorruptRow`] when a count, byte total, or stored column
    /// cannot be read.
    pub async fn trim_history(&mut self) -> Result<(usize, usize), StoreError> {
        let tx = self
            .conn
            .transaction()
            .await
            .map_err(|source| sqlite_error(&self.path, source))?;
        let trimmed = trim_history_conn(&tx, &self.path, self.caps).await?;
        tx.commit()
            .await
            .map_err(|source| sqlite_error(&self.path, source))?;
        if trimmed.0 > 0 {
            self.log_trim(trimmed.0, trimmed.1);
        }
        Ok(trimmed)
    }

    /// Reclaims free pages with `VACUUM` when the file length exceeds
    /// `4 * live_payload_bytes + COMPACT_SLACK_BYTES`, logging
    /// `Compacted store <path> from <before> to <after> bytes` only when it
    /// runs. Returns `true` when compaction ran.
    async fn compact_if_wasteful(&mut self) -> Result<bool, StoreError> {
        let before = std::fs::metadata(&self.path).map_or(0, |meta| meta.len());
        let live = u64::try_from(self.live_payload_bytes().await?).unwrap_or(u64::MAX);
        let threshold = live.saturating_mul(4).saturating_add(COMPACT_SLACK_BYTES);
        if before <= threshold {
            return Ok(false);
        }
        self.conn
            .execute("VACUUM", ())
            .await
            .map_err(|source| self.sqlite_error(source))?;
        let after = std::fs::metadata(&self.path).map_or(0, |meta| meta.len());
        (self.log)(&format!(
            "Compacted store {} from {before} to {after} bytes",
            self.path.display()
        ));
        Ok(true)
    }

    /// Returns all pending rows (`acked_at_ms IS NULL`) ordered by `seq`,
    /// oldest first.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the query fails or
    /// [`StoreError::CorruptRow`] when a stored column has an unexpected type
    /// or length.
    pub async fn pending_rows(&self) -> Result<Vec<RecordRow>, StoreError> {
        self.query_records(
            "SELECT seq, node_id, record_id, payload, temperature_centi_c, received_at_ms, committed_at_ms, acked_at_ms \
             FROM records WHERE acked_at_ms IS NULL ORDER BY seq",
        )
        .await
    }

    /// Returns all acked history rows (`acked_at_ms IS NOT NULL`) ordered by
    /// `(acked_at_ms, seq)`, oldest first.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the query fails or
    /// [`StoreError::CorruptRow`] when a stored column has an unexpected type
    /// or length.
    pub async fn history_rows(&self) -> Result<Vec<RecordRow>, StoreError> {
        self.query_records(
            "SELECT seq, node_id, record_id, payload, temperature_centi_c, received_at_ms, committed_at_ms, acked_at_ms \
             FROM records WHERE acked_at_ms IS NOT NULL ORDER BY acked_at_ms, seq",
        )
        .await
    }

    /// Returns the pending row with the lowest `seq`, or `None` when empty.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the query fails or
    /// [`StoreError::CorruptRow`] when a stored column has an unexpected type
    /// or length.
    pub async fn next_pending(&self) -> Result<Option<RecordRow>, StoreError> {
        let mut rows = self
            .conn
            .query(
                "SELECT seq, node_id, record_id, payload, temperature_centi_c, received_at_ms, committed_at_ms, acked_at_ms \
                 FROM records WHERE acked_at_ms IS NULL ORDER BY seq LIMIT 1",
                (),
            )
            .await
            .map_err(|source| self.sqlite_error(source))?;
        let Some(row) = rows
            .next()
            .await
            .map_err(|source| self.sqlite_error(source))?
        else {
            return Ok(None);
        };
        Ok(Some(decode_record_row(&row, &self.path)?))
    }

    /// Returns up to `limit` pending rows with the lowest `seq` for the node
    /// of the oldest pending row, in `seq` order.
    ///
    /// An acknowledgment names one node, so a batch never mixes nodes: the
    /// oldest pending row chooses the node and later rows for other nodes are
    /// skipped. An empty queue yields an empty batch.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the query fails or
    /// [`StoreError::CorruptRow`] when a stored column has an unexpected type
    /// or length.
    pub async fn next_pending_batch(&self, limit: usize) -> Result<Vec<RecordRow>, StoreError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut rows = self
            .conn
            .query(
                "SELECT seq, node_id, record_id, payload, temperature_centi_c, received_at_ms, committed_at_ms, acked_at_ms \
                 FROM records \
                 WHERE acked_at_ms IS NULL \
                   AND node_id = (SELECT node_id FROM records WHERE acked_at_ms IS NULL ORDER BY seq LIMIT 1) \
                 ORDER BY seq LIMIT ?1",
                (limit,),
            )
            .await
            .map_err(|source| self.sqlite_error(source))?;
        let mut batch = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|source| self.sqlite_error(source))?
        {
            batch.push(decode_record_row(&row, &self.path)?);
        }
        Ok(batch)
    }

    /// Returns the number of pending rows (`acked_at_ms IS NULL`).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the count fails or
    /// [`StoreError::CorruptRow`] when the count cannot be represented.
    pub async fn pending_count(&self) -> Result<usize, StoreError> {
        let count = pending_count_conn(&self.conn, &self.path).await?;
        usize::try_from(count).map_err(|_| StoreError::CorruptRow {
            path: self.path.clone(),
            column: "pending_count",
        })
    }

    /// Returns the number of acked history rows (`acked_at_ms IS NOT NULL`).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the count fails or
    /// [`StoreError::CorruptRow`] when the count cannot be represented.
    pub async fn history_count(&self) -> Result<usize, StoreError> {
        let count = history_count_conn(&self.conn, &self.path).await?;
        usize::try_from(count).map_err(|_| StoreError::CorruptRow {
            path: self.path.clone(),
            column: "history_count",
        })
    }

    /// Returns the total payload bytes across pending rows
    /// (`SUM(length(payload))`), the quantity bounded by `max_pending_bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the sum fails or
    /// [`StoreError::CorruptRow`] when the total cannot be represented.
    pub async fn pending_bytes(&self) -> Result<usize, StoreError> {
        let bytes = pending_bytes_conn(&self.conn, &self.path).await?;
        usize::try_from(bytes).map_err(|_| StoreError::CorruptRow {
            path: self.path.clone(),
            column: "pending_bytes",
        })
    }

    /// Returns the total payload bytes across acked history rows
    /// (`SUM(length(payload))`), the quantity bounded by `max_history_bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the sum fails or
    /// [`StoreError::CorruptRow`] when the total cannot be represented.
    pub async fn history_bytes(&self) -> Result<usize, StoreError> {
        let bytes = history_bytes_conn(&self.conn, &self.path).await?;
        usize::try_from(bytes).map_err(|_| StoreError::CorruptRow {
            path: self.path.clone(),
            column: "history_bytes",
        })
    }

    /// Returns the total payload bytes across all retained rows, the quantity
    /// compared against the startup compaction threshold.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the sum fails or
    /// [`StoreError::CorruptRow`] when the total cannot be represented.
    pub async fn live_payload_bytes(&self) -> Result<usize, StoreError> {
        let bytes = live_payload_bytes_conn(&self.conn, &self.path).await?;
        usize::try_from(bytes).map_err(|_| StoreError::CorruptRow {
            path: self.path.clone(),
            column: "live_payload_bytes",
        })
    }

    /// Returns the most recent `limit` stored readings in ascending `seq`
    /// order.
    ///
    /// The result is the tail of the insertion order across pending and acked
    /// rows: with five stored rows, `recent_readings(2)` returns rows four and
    /// five, oldest first. A `limit` larger than the row count returns every
    /// row.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the query fails or
    /// [`StoreError::CorruptRow`] when a stored column has an unexpected type
    /// or length.
    pub async fn recent_readings(&self, limit: usize) -> Result<Vec<Reading>, StoreError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut rows = self
            .conn
            .query(
                "SELECT node_id, record_id, temperature_centi_c FROM records ORDER BY seq DESC LIMIT ?1",
                (limit,),
            )
            .await
            .map_err(|source| self.sqlite_error(source))?;
        let mut readings = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|source| self.sqlite_error(source))?
        {
            let temperature = integer(&row, 2, &self.path, "temperature_centi_c")?;
            readings.push(Reading {
                node: NodeId(blob_id(&row, 0, &self.path, "node_id")?),
                record: RecordId(blob_id(&row, 1, &self.path, "record_id")?),
                temperature_centi_c: i16::try_from(temperature).map_err(|_| {
                    StoreError::CorruptRow {
                        path: self.path.clone(),
                        column: "temperature_centi_c",
                    }
                })?,
            });
        }
        readings.reverse();
        Ok(readings)
    }

    /// Returns the distinct node IDs present in the `records` table, sorted by
    /// their 16 raw bytes.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the query fails or
    /// [`StoreError::CorruptRow`] when a stored node ID is not 16 bytes.
    pub async fn record_nodes(&self) -> Result<Vec<[u8; 16]>, StoreError> {
        let mut rows = self
            .conn
            .query("SELECT DISTINCT node_id FROM records ORDER BY node_id", ())
            .await
            .map_err(|source| self.sqlite_error(source))?;
        let mut nodes = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|source| self.sqlite_error(source))?
        {
            nodes.push(blob_id(&row, 0, &self.path, "node_id")?);
        }
        Ok(nodes)
    }

    /// Returns the aggregate counters and timestamps for the retained records.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the query fails or
    /// [`StoreError::CorruptRow`] when a stored count or timestamp cannot be
    /// represented.
    pub async fn record_stats(&self) -> Result<RecordStats, StoreError> {
        let mut rows = self
            .conn
            .query(
                "SELECT \
                   COALESCE(SUM(CASE WHEN acked_at_ms IS NULL THEN 1 ELSE 0 END), 0), \
                   COALESCE(SUM(CASE WHEN acked_at_ms IS NOT NULL THEN 1 ELSE 0 END), 0), \
                   COUNT(*), \
                   MAX(received_at_ms), \
                   MAX(acked_at_ms) \
                 FROM records",
                (),
            )
            .await
            .map_err(|source| self.sqlite_error(source))?;
        let Some(row) = rows
            .next()
            .await
            .map_err(|source| self.sqlite_error(source))?
        else {
            return Err(StoreError::CorruptRow {
                path: self.path.clone(),
                column: "record_stats",
            });
        };
        let count = |index: usize, column: &'static str| -> Result<usize, StoreError> {
            let value = integer(&row, index, &self.path, column)?;
            usize::try_from(value).map_err(|_| StoreError::CorruptRow {
                path: self.path.clone(),
                column,
            })
        };
        Ok(RecordStats {
            pending: count(0, "pending_count")?,
            uploaded: count(1, "uploaded_count")?,
            history: count(2, "history_count")?,
            last_received_at_ms: optional_integer(&row, 3, &self.path, "last_received_at_ms")?,
            last_ack_at_ms: optional_integer(&row, 4, &self.path, "last_ack_at_ms")?,
        })
    }

    /// Inserts a `pending` config request and returns the stored row.
    ///
    /// `detail` starts empty and `created_at_ms`/`updated_at_ms` both start
    /// at `created_at_ms`. The schema enforces `base_revision >= 0`,
    /// `revision > 0`, and `interval_ms > 0`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the insert fails (including a
    /// schema CHECK violation) or the transaction cannot commit.
    pub async fn insert_config_request(
        &mut self,
        node_id: &[u8; 16],
        base_revision: i64,
        revision: i64,
        interval_ms: i64,
        created_at_ms: i64,
    ) -> Result<ConfigRequestRow, StoreError> {
        let tx = self
            .conn
            .transaction()
            .await
            .map_err(|source| sqlite_error(&self.path, source))?;
        tx.execute(
            "INSERT INTO config_requests \
             (node_id, base_revision, revision, interval_ms, state, detail, created_at_ms, updated_at_ms) \
             VALUES (?1, ?2, ?3, ?4, 'pending', '', ?5, ?5)",
            (
                node_id.to_vec(),
                base_revision,
                revision,
                interval_ms,
                created_at_ms,
            ),
        )
        .await
        .map_err(|source| sqlite_error(&self.path, source))?;
        let id = tx.last_insert_rowid();
        tx.commit()
            .await
            .map_err(|source| sqlite_error(&self.path, source))?;
        Ok(ConfigRequestRow {
            id,
            node_id: *node_id,
            base_revision,
            revision,
            interval_ms,
            state: ConfigRequestState::Pending,
            detail: String::new(),
            created_at_ms,
            updated_at_ms: created_at_ms,
        })
    }

    /// Moves a `pending` config request to a terminal state with the server's
    /// `detail`.
    ///
    /// Accepted, rejected_stale, and invalid rows are terminal: an update for
    /// a row that is missing or no longer `pending` is a no-op and returns
    /// `false`. Returns `true` when the row changed.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the update fails.
    pub async fn update_config_request(
        &mut self,
        id: i64,
        state: ConfigRequestState,
        detail: &str,
        updated_at_ms: i64,
    ) -> Result<bool, StoreError> {
        let updated = self
            .conn
            .execute(
                "UPDATE config_requests SET state = ?1, detail = ?2, updated_at_ms = ?3 \
                 WHERE id = ?4 AND state = 'pending'",
                (state.as_str(), detail, updated_at_ms, id),
            )
            .await
            .map_err(|source| self.sqlite_error(source))?;
        Ok(updated > 0)
    }

    /// Returns all config request rows ordered by `id`, oldest first.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the query fails or
    /// [`StoreError::CorruptRow`] when a stored column has an unexpected type
    /// or value.
    pub async fn config_requests(&self) -> Result<Vec<ConfigRequestRow>, StoreError> {
        self.query_config_requests(
            "SELECT id, node_id, base_revision, revision, interval_ms, state, detail, created_at_ms, updated_at_ms \
             FROM config_requests ORDER BY id",
        )
        .await
    }

    /// Returns the `pending` config request rows ordered by `id`, oldest
    /// first, for the uplink task to submit.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the query fails or
    /// [`StoreError::CorruptRow`] when a stored column has an unexpected type
    /// or value.
    pub async fn pending_config_requests(&self) -> Result<Vec<ConfigRequestRow>, StoreError> {
        self.query_config_requests(
            "SELECT id, node_id, base_revision, revision, interval_ms, state, detail, created_at_ms, updated_at_ms \
             FROM config_requests WHERE state = 'pending' ORDER BY id",
        )
        .await
    }

    /// Records a desired config revision for a node in `config_state`.
    ///
    /// The cached desired revision/interval is updated only when `revision`
    /// is greater than or equal to the cached desired revision (or no desired
    /// revision is cached yet); an older revision is ignored and returns
    /// `false`. Returns `true` when the row changed.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the transaction fails or
    /// [`StoreError::CorruptRow`] when the cached row cannot be decoded.
    pub async fn record_desired_config(
        &mut self,
        node_id: &[u8; 16],
        revision: i64,
        interval_ms: i64,
        updated_at_ms: i64,
    ) -> Result<bool, StoreError> {
        let tx = self
            .conn
            .transaction()
            .await
            .map_err(|source| sqlite_error(&self.path, source))?;
        let existing = config_state_for_conn(&tx, &self.path, node_id).await?;
        let updated = match existing {
            Some(row) => match row.desired_revision {
                Some(previous) if revision < previous => false,
                _ => {
                    tx.execute(
                        "UPDATE config_state SET desired_revision = ?1, desired_interval_ms = ?2, updated_at_ms = ?3 \
                         WHERE node_id = ?4",
                        (revision, interval_ms, updated_at_ms, node_id.to_vec()),
                    )
                    .await
                    .map_err(|source| sqlite_error(&self.path, source))?;
                    true
                }
            },
            None => {
                tx.execute(
                    "INSERT INTO config_state \
                     (node_id, desired_revision, desired_interval_ms, updated_at_ms) \
                     VALUES (?1, ?2, ?3, ?4)",
                    (node_id.to_vec(), revision, interval_ms, updated_at_ms),
                )
                .await
                .map_err(|source| sqlite_error(&self.path, source))?;
                true
            }
        };
        tx.commit()
            .await
            .map_err(|source| sqlite_error(&self.path, source))?;
        Ok(updated)
    }

    /// Records a node-confirmed applied config revision for a node in
    /// `config_state`.
    ///
    /// The cached applied revision/interval is updated only when `revision`
    /// is greater than or equal to the cached applied revision (or no applied
    /// revision is cached yet); an older revision is ignored and returns
    /// `false`. Returns `true` when the row changed.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the transaction fails or
    /// [`StoreError::CorruptRow`] when the cached row cannot be decoded.
    pub async fn record_applied_config(
        &mut self,
        node_id: &[u8; 16],
        revision: i64,
        interval_ms: i64,
        updated_at_ms: i64,
    ) -> Result<bool, StoreError> {
        let tx = self
            .conn
            .transaction()
            .await
            .map_err(|source| sqlite_error(&self.path, source))?;
        let existing = config_state_for_conn(&tx, &self.path, node_id).await?;
        let updated = match existing {
            Some(row) => match row.applied_revision {
                Some(previous) if revision < previous => false,
                _ => {
                    tx.execute(
                        "UPDATE config_state SET applied_revision = ?1, applied_interval_ms = ?2, updated_at_ms = ?3 \
                         WHERE node_id = ?4",
                        (revision, interval_ms, updated_at_ms, node_id.to_vec()),
                    )
                    .await
                    .map_err(|source| sqlite_error(&self.path, source))?;
                    true
                }
            },
            None => {
                tx.execute(
                    "INSERT INTO config_state \
                     (node_id, applied_revision, applied_interval_ms, updated_at_ms) \
                     VALUES (?1, ?2, ?3, ?4)",
                    (node_id.to_vec(), revision, interval_ms, updated_at_ms),
                )
                .await
                .map_err(|source| sqlite_error(&self.path, source))?;
                true
            }
        };
        tx.commit()
            .await
            .map_err(|source| sqlite_error(&self.path, source))?;
        Ok(updated)
    }

    /// Returns all `config_state` rows ordered by `node_id`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the query fails or
    /// [`StoreError::CorruptRow`] when a stored column has an unexpected type
    /// or length.
    pub async fn config_state(&self) -> Result<Vec<ConfigStateRow>, StoreError> {
        let mut rows = self
            .conn
            .query(
                "SELECT node_id, desired_revision, desired_interval_ms, applied_revision, applied_interval_ms, updated_at_ms \
                 FROM config_state ORDER BY node_id",
                (),
            )
            .await
            .map_err(|source| self.sqlite_error(source))?;
        let mut out = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|source| self.sqlite_error(source))?
        {
            out.push(decode_config_state(&row, &self.path)?);
        }
        Ok(out)
    }

    /// Returns the cached `config_state` row for `node_id`, if any.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the query fails or
    /// [`StoreError::CorruptRow`] when a stored column has an unexpected type
    /// or length.
    pub async fn config_state_for(
        &self,
        node_id: &[u8; 16],
    ) -> Result<Option<ConfigStateRow>, StoreError> {
        config_state_for_conn(&self.conn, &self.path, node_id).await
    }

    async fn query_records(&self, sql: &str) -> Result<Vec<RecordRow>, StoreError> {
        let mut rows = self
            .conn
            .query(sql, ())
            .await
            .map_err(|source| self.sqlite_error(source))?;
        let mut out = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|source| self.sqlite_error(source))?
        {
            out.push(decode_record_row(&row, &self.path)?);
        }
        Ok(out)
    }

    async fn query_config_requests(&self, sql: &str) -> Result<Vec<ConfigRequestRow>, StoreError> {
        let mut rows = self
            .conn
            .query(sql, ())
            .await
            .map_err(|source| self.sqlite_error(source))?;
        let mut out = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|source| self.sqlite_error(source))?
        {
            out.push(decode_config_request(&row, &self.path)?);
        }
        Ok(out)
    }

    fn log_trim(&self, rows: usize, bytes: usize) {
        (self.log)(&format!("Trimmed local history rows={rows} bytes={bytes}"));
    }

    fn sqlite_error(&self, source: turso::Error) -> StoreError {
        StoreError::Sqlite {
            path: self.path.clone(),
            source,
        }
    }
}

fn validate_caps(path: &Path, caps: StoreCaps) -> Result<(), StoreError> {
    for (cap, value) in [
        ("max_pending_rows", caps.max_pending_rows),
        ("max_pending_bytes", caps.max_pending_bytes),
        ("max_history_rows", caps.max_history_rows),
        ("max_history_bytes", caps.max_history_bytes),
    ] {
        if value == 0 {
            return Err(StoreError::InvalidCap {
                path: path.to_path_buf(),
                cap,
                value,
            });
        }
    }
    Ok(())
}

fn sqlite_error(path: &Path, source: turso::Error) -> StoreError {
    StoreError::Sqlite {
        path: path.to_path_buf(),
        source,
    }
}

async fn trim_history_conn(
    conn: &Connection,
    path: &Path,
    caps: StoreCaps,
) -> Result<(usize, usize), StoreError> {
    let mut trimmed_rows = 0usize;
    let mut trimmed_bytes = 0usize;
    let max_rows = i64::try_from(caps.max_history_rows).unwrap_or(i64::MAX);
    let count = history_count_conn(conn, path).await?;
    if count > max_rows {
        let (rows, bytes) = evict_oldest_acked(conn, path, count - max_rows).await?;
        trimmed_rows += rows;
        trimmed_bytes += bytes;
    }
    let max_bytes = i64::try_from(caps.max_history_bytes).unwrap_or(i64::MAX);
    if history_bytes_conn(conn, path).await? > max_bytes {
        let (rows, bytes) = evict_oldest_acked_for_bytes(conn, path, max_bytes).await?;
        trimmed_rows += rows;
        trimmed_bytes += bytes;
    }
    Ok((trimmed_rows, trimmed_bytes))
}

async fn config_state_for_conn(
    conn: &Connection,
    path: &Path,
    node_id: &[u8; 16],
) -> Result<Option<ConfigStateRow>, StoreError> {
    let mut rows = conn
        .query(
            "SELECT node_id, desired_revision, desired_interval_ms, applied_revision, applied_interval_ms, updated_at_ms \
             FROM config_state WHERE node_id = ?1",
            (node_id.to_vec(),),
        )
        .await
        .map_err(|source| sqlite_error(path, source))?;
    let Some(row) = rows
        .next()
        .await
        .map_err(|source| sqlite_error(path, source))?
    else {
        return Ok(None);
    };
    Ok(Some(decode_config_state(&row, path)?))
}

async fn pending_count_conn(conn: &Connection, path: &Path) -> Result<i64, StoreError> {
    let mut rows = conn
        .query("SELECT COUNT(*) FROM records WHERE acked_at_ms IS NULL", ())
        .await
        .map_err(|source| sqlite_error(path, source))?;
    let row = rows
        .next()
        .await
        .map_err(|source| sqlite_error(path, source))?;
    let Some(row) = row else {
        return Err(StoreError::CorruptRow {
            path: path.to_path_buf(),
            column: "count",
        });
    };
    integer(&row, 0, path, "count")
}

async fn history_count_conn(conn: &Connection, path: &Path) -> Result<i64, StoreError> {
    let mut rows = conn
        .query(
            "SELECT COUNT(*) FROM records WHERE acked_at_ms IS NOT NULL",
            (),
        )
        .await
        .map_err(|source| sqlite_error(path, source))?;
    let row = rows
        .next()
        .await
        .map_err(|source| sqlite_error(path, source))?;
    let Some(row) = row else {
        return Err(StoreError::CorruptRow {
            path: path.to_path_buf(),
            column: "count",
        });
    };
    integer(&row, 0, path, "count")
}

async fn pending_bytes_conn(conn: &Connection, path: &Path) -> Result<i64, StoreError> {
    let mut rows = conn
        .query(
            "SELECT COALESCE(SUM(length(payload)), 0) FROM records WHERE acked_at_ms IS NULL",
            (),
        )
        .await
        .map_err(|source| sqlite_error(path, source))?;
    let row = rows
        .next()
        .await
        .map_err(|source| sqlite_error(path, source))?;
    let Some(row) = row else {
        return Err(StoreError::CorruptRow {
            path: path.to_path_buf(),
            column: "payload_bytes",
        });
    };
    integer(&row, 0, path, "payload_bytes")
}

async fn history_bytes_conn(conn: &Connection, path: &Path) -> Result<i64, StoreError> {
    let mut rows = conn
        .query(
            "SELECT COALESCE(SUM(length(payload)), 0) FROM records WHERE acked_at_ms IS NOT NULL",
            (),
        )
        .await
        .map_err(|source| sqlite_error(path, source))?;
    let row = rows
        .next()
        .await
        .map_err(|source| sqlite_error(path, source))?;
    let Some(row) = row else {
        return Err(StoreError::CorruptRow {
            path: path.to_path_buf(),
            column: "payload_bytes",
        });
    };
    integer(&row, 0, path, "payload_bytes")
}

async fn live_payload_bytes_conn(conn: &Connection, path: &Path) -> Result<i64, StoreError> {
    let mut rows = conn
        .query("SELECT COALESCE(SUM(length(payload)), 0) FROM records", ())
        .await
        .map_err(|source| sqlite_error(path, source))?;
    let row = rows
        .next()
        .await
        .map_err(|source| sqlite_error(path, source))?;
    let Some(row) = row else {
        return Err(StoreError::CorruptRow {
            path: path.to_path_buf(),
            column: "payload_bytes",
        });
    };
    integer(&row, 0, path, "payload_bytes")
}

async fn evict_oldest_pending(
    conn: &Connection,
    path: &Path,
    count: i64,
    reason: EvictionReason,
    evicted: &mut Vec<EvictedRow>,
) -> Result<(), StoreError> {
    if count <= 0 {
        return Ok(());
    }
    {
        let mut rows = conn
            .query(
                "SELECT node_id, record_id FROM records \
                 WHERE acked_at_ms IS NULL ORDER BY seq LIMIT ?1",
                (count,),
            )
            .await
            .map_err(|source| sqlite_error(path, source))?;
        while let Some(row) = rows
            .next()
            .await
            .map_err(|source| sqlite_error(path, source))?
        {
            evicted.push(EvictedRow {
                node_id: blob_id(&row, 0, path, "node_id")?,
                record_id: blob_id(&row, 1, path, "record_id")?,
                reason,
            });
        }
    }
    conn.execute(
        "DELETE FROM records WHERE seq IN \
         (SELECT seq FROM records WHERE acked_at_ms IS NULL ORDER BY seq LIMIT ?1)",
        (count,),
    )
    .await
    .map_err(|source| sqlite_error(path, source))?;
    Ok(())
}

async fn evict_pending_for_bytes(
    conn: &Connection,
    path: &Path,
    max_bytes: i64,
    evicted: &mut Vec<EvictedRow>,
) -> Result<(), StoreError> {
    let mut total = pending_bytes_conn(conn, path).await?;
    if total <= max_bytes {
        return Ok(());
    }
    let mut count = 0i64;
    {
        let mut rows = conn
            .query(
                "SELECT node_id, record_id, length(payload) FROM records \
                 WHERE acked_at_ms IS NULL ORDER BY seq",
                (),
            )
            .await
            .map_err(|source| sqlite_error(path, source))?;
        while total > max_bytes {
            let Some(row) = rows
                .next()
                .await
                .map_err(|source| sqlite_error(path, source))?
            else {
                break;
            };
            let node_id = blob_id(&row, 0, path, "node_id")?;
            let record_id = blob_id(&row, 1, path, "record_id")?;
            let payload_bytes = integer(&row, 2, path, "payload_bytes")?;
            total -= payload_bytes;
            count += 1;
            evicted.push(EvictedRow {
                node_id,
                record_id,
                reason: EvictionReason::MaxBytes,
            });
        }
    }
    if count > 0 {
        conn.execute(
            "DELETE FROM records WHERE seq IN \
             (SELECT seq FROM records WHERE acked_at_ms IS NULL ORDER BY seq LIMIT ?1)",
            (count,),
        )
        .await
        .map_err(|source| sqlite_error(path, source))?;
    }
    Ok(())
}

async fn evict_oldest_acked(
    conn: &Connection,
    path: &Path,
    count: i64,
) -> Result<(usize, usize), StoreError> {
    if count <= 0 {
        return Ok((0, 0));
    }
    let mut seen = 0i64;
    let mut bytes = 0usize;
    {
        let mut rows = conn
            .query(
                "SELECT length(payload) FROM records \
                 WHERE acked_at_ms IS NOT NULL ORDER BY acked_at_ms, seq LIMIT ?1",
                (count,),
            )
            .await
            .map_err(|source| sqlite_error(path, source))?;
        while let Some(row) = rows
            .next()
            .await
            .map_err(|source| sqlite_error(path, source))?
        {
            let payload_bytes = integer(&row, 0, path, "length(payload)")?;
            bytes += usize::try_from(payload_bytes).map_err(|_| StoreError::CorruptRow {
                path: path.to_path_buf(),
                column: "length(payload)",
            })?;
            seen += 1;
        }
    }
    if seen > 0 {
        conn.execute(
            "DELETE FROM records WHERE seq IN \
             (SELECT seq FROM records WHERE acked_at_ms IS NOT NULL ORDER BY acked_at_ms, seq LIMIT ?1)",
            (seen,),
        )
        .await
        .map_err(|source| sqlite_error(path, source))?;
    }
    let rows_trimmed = usize::try_from(seen).map_err(|_| StoreError::CorruptRow {
        path: path.to_path_buf(),
        column: "trimmed_rows",
    })?;
    Ok((rows_trimmed, bytes))
}

async fn evict_oldest_acked_for_bytes(
    conn: &Connection,
    path: &Path,
    max_bytes: i64,
) -> Result<(usize, usize), StoreError> {
    let mut total = history_bytes_conn(conn, path).await?;
    if total <= max_bytes {
        return Ok((0, 0));
    }
    let mut count = 0i64;
    let mut bytes = 0usize;
    {
        let mut rows = conn
            .query(
                "SELECT length(payload) FROM records \
                 WHERE acked_at_ms IS NOT NULL ORDER BY acked_at_ms, seq",
                (),
            )
            .await
            .map_err(|source| sqlite_error(path, source))?;
        while total > max_bytes {
            let Some(row) = rows
                .next()
                .await
                .map_err(|source| sqlite_error(path, source))?
            else {
                break;
            };
            let payload_bytes = integer(&row, 0, path, "length(payload)")?;
            total -= payload_bytes;
            count += 1;
            bytes += usize::try_from(payload_bytes).map_err(|_| StoreError::CorruptRow {
                path: path.to_path_buf(),
                column: "length(payload)",
            })?;
        }
    }
    if count > 0 {
        conn.execute(
            "DELETE FROM records WHERE seq IN \
             (SELECT seq FROM records WHERE acked_at_ms IS NOT NULL ORDER BY acked_at_ms, seq LIMIT ?1)",
            (count,),
        )
        .await
        .map_err(|source| sqlite_error(path, source))?;
    }
    let rows_trimmed = usize::try_from(count).map_err(|_| StoreError::CorruptRow {
        path: path.to_path_buf(),
        column: "trimmed_rows",
    })?;
    Ok((rows_trimmed, bytes))
}

fn decode_record_row(row: &turso::Row, path: &Path) -> Result<RecordRow, StoreError> {
    let temperature = integer(row, 4, path, "temperature_centi_c")?;
    Ok(RecordRow {
        seq: integer(row, 0, path, "seq")?,
        node_id: blob_id(row, 1, path, "node_id")?,
        record_id: blob_id(row, 2, path, "record_id")?,
        payload: blob(row, 3, path, "payload")?,
        temperature_centi_c: i16::try_from(temperature).map_err(|_| StoreError::CorruptRow {
            path: path.to_path_buf(),
            column: "temperature_centi_c",
        })?,
        received_at_ms: integer(row, 5, path, "received_at_ms")?,
        committed_at_ms: integer(row, 6, path, "committed_at_ms")?,
        acked_at_ms: optional_integer(row, 7, path, "acked_at_ms")?,
    })
}

fn decode_config_request(row: &turso::Row, path: &Path) -> Result<ConfigRequestRow, StoreError> {
    let state_text = text(row, 5, path, "state")?;
    let state = parse_config_request_state(&state_text).ok_or_else(|| StoreError::CorruptRow {
        path: path.to_path_buf(),
        column: "state",
    })?;
    Ok(ConfigRequestRow {
        id: integer(row, 0, path, "id")?,
        node_id: blob_id(row, 1, path, "node_id")?,
        base_revision: integer(row, 2, path, "base_revision")?,
        revision: integer(row, 3, path, "revision")?,
        interval_ms: integer(row, 4, path, "interval_ms")?,
        state,
        detail: text(row, 6, path, "detail")?,
        created_at_ms: integer(row, 7, path, "created_at_ms")?,
        updated_at_ms: integer(row, 8, path, "updated_at_ms")?,
    })
}

fn decode_config_state(row: &turso::Row, path: &Path) -> Result<ConfigStateRow, StoreError> {
    Ok(ConfigStateRow {
        node_id: blob_id(row, 0, path, "node_id")?,
        desired_revision: optional_integer(row, 1, path, "desired_revision")?,
        desired_interval_ms: optional_integer(row, 2, path, "desired_interval_ms")?,
        applied_revision: optional_integer(row, 3, path, "applied_revision")?,
        applied_interval_ms: optional_integer(row, 4, path, "applied_interval_ms")?,
        updated_at_ms: integer(row, 5, path, "updated_at_ms")?,
    })
}

fn blob_id(
    row: &turso::Row,
    index: usize,
    path: &Path,
    column: &'static str,
) -> Result<[u8; 16], StoreError> {
    let value = row
        .get_value(index)
        .map_err(|source| sqlite_error(path, source))?;
    let Some(bytes) = value.as_blob() else {
        return Err(StoreError::CorruptRow {
            path: path.to_path_buf(),
            column,
        });
    };
    bytes
        .as_slice()
        .try_into()
        .map_err(|_| StoreError::CorruptRow {
            path: path.to_path_buf(),
            column,
        })
}

fn blob(
    row: &turso::Row,
    index: usize,
    path: &Path,
    column: &'static str,
) -> Result<Vec<u8>, StoreError> {
    let value = row
        .get_value(index)
        .map_err(|source| sqlite_error(path, source))?;
    value
        .as_blob()
        .cloned()
        .ok_or_else(|| StoreError::CorruptRow {
            path: path.to_path_buf(),
            column,
        })
}

fn integer(
    row: &turso::Row,
    index: usize,
    path: &Path,
    column: &'static str,
) -> Result<i64, StoreError> {
    let value = row
        .get_value(index)
        .map_err(|source| sqlite_error(path, source))?;
    value
        .as_integer()
        .copied()
        .ok_or_else(|| StoreError::CorruptRow {
            path: path.to_path_buf(),
            column,
        })
}

fn optional_integer(
    row: &turso::Row,
    index: usize,
    path: &Path,
    column: &'static str,
) -> Result<Option<i64>, StoreError> {
    let value = row
        .get_value(index)
        .map_err(|source| sqlite_error(path, source))?;
    if value.is_null() {
        return Ok(None);
    }
    value
        .as_integer()
        .copied()
        .map(Some)
        .ok_or_else(|| StoreError::CorruptRow {
            path: path.to_path_buf(),
            column,
        })
}

fn text(
    row: &turso::Row,
    index: usize,
    path: &Path,
    column: &'static str,
) -> Result<String, StoreError> {
    let value = row
        .get_value(index)
        .map_err(|source| sqlite_error(path, source))?;
    value
        .as_text()
        .cloned()
        .ok_or_else(|| StoreError::CorruptRow {
            path: path.to_path_buf(),
            column,
        })
}

/// Formats a 16-byte identifier as 32 lowercase hex characters.
fn encode_hex(id: &[u8; 16]) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(32);
    for byte in id {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    const NODE: [u8; 16] = [1; 16];

    fn record(byte: u8) -> [u8; 16] {
        [byte; 16]
    }

    fn record_index(index: u32) -> [u8; 16] {
        let mut bytes = [0u8; 16];
        bytes[..4].copy_from_slice(&index.to_be_bytes());
        bytes
    }

    fn fixed_payload(len: usize) -> Vec<u8> {
        vec![0xab; len]
    }

    fn hex(id: &[u8; 16]) -> String {
        encode_hex(id)
    }

    fn silent_logger() -> Logger {
        Arc::new(|_| {})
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

    async fn open_store(path: &Path, caps: StoreCaps) -> Store {
        Store::open(path, caps, silent_logger())
            .await
            .expect("store opens")
    }

    fn caps_with_pending(max_pending_rows: usize, max_pending_bytes: usize) -> StoreCaps {
        StoreCaps {
            max_pending_rows,
            max_pending_bytes,
            ..StoreCaps::default()
        }
    }

    fn caps_with_history(max_history_rows: usize, max_history_bytes: usize) -> StoreCaps {
        StoreCaps {
            max_history_rows,
            max_history_bytes,
            ..StoreCaps::default()
        }
    }

    #[tokio::test]
    async fn open_creates_schema_version_one_and_rejects_newer_schema() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let store = open_store(&path, StoreCaps::default()).await;
        assert_eq!(SCHEMA_VERSION, 1);
        assert_eq!(store.schema_version().await.unwrap(), SCHEMA_VERSION);
        assert_eq!(store.path(), path.as_path());
        assert_eq!(store.caps(), StoreCaps::default());
        assert_eq!(
            StoreCaps::default(),
            StoreCaps {
                max_pending_rows: 10_000,
                max_pending_bytes: 16 * 1024 * 1024,
                max_history_rows: 2_000,
                max_history_bytes: 4 * 1024 * 1024,
            }
        );
        drop(store);

        {
            let db = Builder::new_local(path.to_str().unwrap())
                .build()
                .await
                .unwrap();
            let conn = db.connect().unwrap();
            conn.execute("PRAGMA user_version = 2", ()).await.unwrap();
        }
        let error = Store::open(&path, StoreCaps::default(), silent_logger())
            .await
            .err()
            .expect("newer schema rejected");
        let message = error.to_string();
        assert!(
            message.contains("schema version 2") && message.contains("supported version 1"),
            "error was: {message}"
        );
        assert!(
            message.contains(path.to_str().unwrap()),
            "error did not name the path: {message}"
        );
    }

    #[tokio::test]
    async fn open_errors_name_the_path_and_reject_zero_caps() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing").join("store.db");
        let error = Store::open(&missing, StoreCaps::default(), silent_logger())
            .await
            .err()
            .expect("missing parent rejected");
        assert!(
            error.to_string().contains(missing.to_str().unwrap()),
            "error did not name the path: {error}"
        );

        let path = dir.path().join("store.db");
        let invalid_caps = [
            (
                "max_pending_rows",
                StoreCaps {
                    max_pending_rows: 0,
                    ..StoreCaps::default()
                },
            ),
            (
                "max_pending_bytes",
                StoreCaps {
                    max_pending_bytes: 0,
                    ..StoreCaps::default()
                },
            ),
            (
                "max_history_rows",
                StoreCaps {
                    max_history_rows: 0,
                    ..StoreCaps::default()
                },
            ),
            (
                "max_history_bytes",
                StoreCaps {
                    max_history_bytes: 0,
                    ..StoreCaps::default()
                },
            ),
        ];
        for (cap, caps) in invalid_caps {
            let error = Store::open(&path, caps, silent_logger())
                .await
                .err()
                .expect("zero cap rejected");
            let message = error.to_string();
            assert!(
                message.contains(path.to_str().unwrap()) && message.contains(cap),
                "error did not name the path and {cap}: {message}"
            );
        }
    }

    #[tokio::test]
    async fn commit_stores_payload_temperature_and_timestamps() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let mut store = open_store(&path, StoreCaps::default()).await;
        let payload = fixed_payload(32);

        let outcome = store
            .commit(&NODE, &record(2), &payload, 2001, 1000, 1001)
            .await
            .unwrap();
        assert_eq!(outcome, CommitOutcome::Stored { evicted: vec![] });
        assert_eq!(store.pending_count().await.unwrap(), 1);
        assert_eq!(store.history_count().await.unwrap(), 0);
        assert_eq!(store.pending_bytes().await.unwrap(), payload.len());
        assert_eq!(store.history_bytes().await.unwrap(), 0);
        assert_eq!(store.live_payload_bytes().await.unwrap(), payload.len());

        let rows = store.pending_rows().await.unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.node_id, NODE);
        assert_eq!(row.record_id, record(2));
        assert_eq!(row.payload, payload);
        assert_eq!(row.temperature_centi_c, 2001);
        assert_eq!(row.received_at_ms, 1000);
        assert_eq!(row.committed_at_ms, 1001);
        assert_eq!(row.acked_at_ms, None);

        let next = store.next_pending().await.unwrap().expect("pending row");
        assert_eq!(next, *row);
        assert!(store.history_rows().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn duplicate_commit_keeps_original_row_value_and_timestamps_and_evicts_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let (logger, lines) = recording_logger();
        let caps = caps_with_pending(1, 400);
        let mut store = Store::open(&path, caps, logger).await.unwrap();
        let original = fixed_payload(200);

        assert_eq!(
            store
                .commit(&NODE, &record(2), &original, 2001, 1000, 1001)
                .await
                .unwrap(),
            CommitOutcome::Stored { evicted: vec![] }
        );
        // Same key with a different payload, value, and timestamps, and even
        // an oversized payload: the original row wins and nothing is evicted.
        for (payload, temperature, received, committed) in [
            (fixed_payload(200), -5i16, 5000i64, 6000i64),
            (fixed_payload(1_000), 9999, 7000, 8000),
        ] {
            assert_eq!(
                store
                    .commit(
                        &NODE,
                        &record(2),
                        &payload,
                        temperature,
                        received,
                        committed
                    )
                    .await
                    .unwrap(),
                CommitOutcome::Duplicate
            );
        }
        assert!(lines.lock().unwrap().is_empty());
        assert_eq!(store.pending_count().await.unwrap(), 1);
        assert_eq!(store.pending_bytes().await.unwrap(), 200);
        let row = store.next_pending().await.unwrap().expect("pending row");
        assert_eq!(row.payload, original);
        assert_eq!(row.temperature_centi_c, 2001);
        assert_eq!(row.received_at_ms, 1000);
        assert_eq!(row.committed_at_ms, 1001);
    }

    #[tokio::test]
    async fn pending_row_cap_evicts_oldest_pending_by_seq_and_logs_reason() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let (logger, lines) = recording_logger();
        let mut store = Store::open(&path, caps_with_pending(2, DEFAULT_STORE_MAX_BYTES), logger)
            .await
            .unwrap();

        assert_eq!(
            store
                .commit(&NODE, &record(1), b"one", 100, 9000, 9000)
                .await
                .unwrap(),
            CommitOutcome::Stored { evicted: vec![] }
        );
        assert_eq!(
            store
                .commit(&NODE, &record(2), b"two", 200, 1000, 1000)
                .await
                .unwrap(),
            CommitOutcome::Stored { evicted: vec![] }
        );
        // Eviction is by insertion seq, not received_at_ms: record 1 has the
        // latest receive time but the lowest seq.
        assert_eq!(
            store
                .commit(&NODE, &record(3), b"three", 300, 5000, 5000)
                .await
                .unwrap(),
            CommitOutcome::Stored {
                evicted: vec![EvictedRow {
                    node_id: NODE,
                    record_id: record(1),
                    reason: EvictionReason::MaxRows,
                }],
            }
        );
        let pending = store.pending_rows().await.unwrap();
        assert_eq!(
            pending.iter().map(|row| row.record_id).collect::<Vec<_>>(),
            vec![record(2), record(3)]
        );
        assert_eq!(
            *lines.lock().unwrap(),
            vec![format!(
                "Evicted oldest pending node={} record={} (store max_rows=2)",
                hex(&NODE),
                hex(&record(1))
            )]
        );

        // Acked rows neither count toward the pending row cap nor get evicted
        // by it.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let mut store = open_store(&path, caps_with_pending(2, DEFAULT_STORE_MAX_BYTES)).await;
        for byte in [1u8, 2, 3] {
            store
                .commit(&NODE, &record(byte), b"x", 1, 1, 1)
                .await
                .unwrap();
        }
        // Pending is [2, 3] after the cap evicted 1; ack 2 and add 4 and 5.
        assert!(store.ack(&NODE, &record(2), 100).await.unwrap());
        assert_eq!(
            store
                .commit(&NODE, &record(4), b"x", 1, 2, 2)
                .await
                .unwrap(),
            CommitOutcome::Stored { evicted: vec![] }
        );
        assert_eq!(
            store
                .commit(&NODE, &record(5), b"x", 1, 3, 3)
                .await
                .unwrap(),
            CommitOutcome::Stored {
                evicted: vec![EvictedRow {
                    node_id: NODE,
                    record_id: record(3),
                    reason: EvictionReason::MaxRows,
                }],
            }
        );
        let pending = store.pending_rows().await.unwrap();
        assert_eq!(
            pending.iter().map(|row| row.record_id).collect::<Vec<_>>(),
            vec![record(4), record(5)]
        );
        let history = store.history_rows().await.unwrap();
        assert_eq!(
            history.iter().map(|row| row.record_id).collect::<Vec<_>>(),
            vec![record(2)]
        );
    }

    #[tokio::test]
    async fn pending_byte_cap_evicts_oldest_pending_and_logs_reason() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let (logger, lines) = recording_logger();
        let mut store = Store::open(&path, caps_with_pending(100, 500), logger)
            .await
            .unwrap();

        for byte in 1..=2u8 {
            assert_eq!(
                store
                    .commit(&NODE, &record(byte), &fixed_payload(200), 1, 1, 1)
                    .await
                    .unwrap(),
                CommitOutcome::Stored { evicted: vec![] }
            );
        }
        assert_eq!(store.pending_bytes().await.unwrap(), 400);
        assert_eq!(
            store
                .commit(&NODE, &record(3), &fixed_payload(200), 1, 3, 3)
                .await
                .unwrap(),
            CommitOutcome::Stored {
                evicted: vec![EvictedRow {
                    node_id: NODE,
                    record_id: record(1),
                    reason: EvictionReason::MaxBytes,
                }],
            }
        );
        assert_eq!(store.pending_count().await.unwrap(), 2);
        assert_eq!(store.pending_bytes().await.unwrap(), 400);
        assert_eq!(
            *lines.lock().unwrap(),
            vec![format!(
                "Evicted oldest pending node={} record={} (store max_bytes=500)",
                hex(&NODE),
                hex(&record(1))
            )]
        );

        // Multiple oldest rows are evicted until the payload total fits.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let mut store = open_store(&path, caps_with_pending(100, 250)).await;
        for byte in 1..=3u8 {
            store
                .commit(&NODE, &record(byte), &fixed_payload(50), 1, 1, 1)
                .await
                .unwrap();
        }
        assert_eq!(
            store
                .commit(&NODE, &record(4), &fixed_payload(200), 1, 4, 4)
                .await
                .unwrap(),
            CommitOutcome::Stored {
                evicted: vec![
                    EvictedRow {
                        node_id: NODE,
                        record_id: record(1),
                        reason: EvictionReason::MaxBytes,
                    },
                    EvictedRow {
                        node_id: NODE,
                        record_id: record(2),
                        reason: EvictionReason::MaxBytes,
                    },
                ],
            }
        );
        assert_eq!(store.pending_count().await.unwrap(), 2);
        assert_eq!(store.pending_bytes().await.unwrap(), 250);
        assert_eq!(
            store
                .next_pending()
                .await
                .unwrap()
                .expect("pending row")
                .record_id,
            record(3)
        );

        // Acked rows do not count toward pending bytes and are never evicted
        // by the pending byte cap.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let mut store = open_store(&path, caps_with_pending(100, 500)).await;
        store
            .commit(&NODE, &record(1), &fixed_payload(300), 1, 1, 1)
            .await
            .unwrap();
        assert!(store.ack(&NODE, &record(1), 10).await.unwrap());
        assert_eq!(
            store
                .commit(&NODE, &record(2), &fixed_payload(300), 1, 2, 2)
                .await
                .unwrap(),
            CommitOutcome::Stored { evicted: vec![] }
        );
        assert_eq!(store.pending_bytes().await.unwrap(), 300);
        assert_eq!(store.history_bytes().await.unwrap(), 300);
        assert_eq!(store.history_count().await.unwrap(), 1);
    }

    #[tokio::test]
    async fn row_and_byte_caps_apply_together_with_reasons() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let (logger, lines) = recording_logger();
        let mut store = Store::open(&path, caps_with_pending(2, 250), logger)
            .await
            .unwrap();

        store
            .commit(&NODE, &record(1), &fixed_payload(100), 1, 1, 1)
            .await
            .unwrap();
        store
            .commit(&NODE, &record(2), &fixed_payload(150), 1, 2, 2)
            .await
            .unwrap();
        assert_eq!(
            store
                .commit(&NODE, &record(3), &fixed_payload(150), 1, 3, 3)
                .await
                .unwrap(),
            CommitOutcome::Stored {
                evicted: vec![
                    EvictedRow {
                        node_id: NODE,
                        record_id: record(1),
                        reason: EvictionReason::MaxRows,
                    },
                    EvictedRow {
                        node_id: NODE,
                        record_id: record(2),
                        reason: EvictionReason::MaxBytes,
                    },
                ],
            }
        );
        assert_eq!(store.pending_count().await.unwrap(), 1);
        assert_eq!(store.pending_bytes().await.unwrap(), 150);
        assert_eq!(
            *lines.lock().unwrap(),
            vec![
                format!(
                    "Evicted oldest pending node={} record={} (store max_rows=2)",
                    hex(&NODE),
                    hex(&record(1))
                ),
                format!(
                    "Evicted oldest pending node={} record={} (store max_bytes=250)",
                    hex(&NODE),
                    hex(&record(2))
                ),
            ]
        );
        let row = store.next_pending().await.unwrap().expect("pending row");
        assert_eq!(row.record_id, record(3));
        assert_eq!(row.payload, fixed_payload(150));
    }

    #[tokio::test]
    async fn oversized_payload_is_rejected_deleted_and_logged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let (logger, lines) = recording_logger();
        let mut store = Store::open(&path, caps_with_pending(10, 300), logger)
            .await
            .unwrap();

        // On an empty queue an oversized payload leaves nothing behind.
        assert_eq!(
            store
                .commit(&NODE, &record(1), &fixed_payload(301), 1, 1, 1)
                .await
                .unwrap(),
            CommitOutcome::Rejected {
                payload_bytes: 301,
                max_bytes: 300,
            }
        );
        assert_eq!(store.pending_count().await.unwrap(), 0);
        assert_eq!(store.pending_bytes().await.unwrap(), 0);
        assert_eq!(store.next_pending().await.unwrap(), None);
        assert_eq!(
            *lines.lock().unwrap(),
            vec![format!(
                "Store rejected node={} record={}: payload 301 bytes exceeds max_bytes=300",
                hex(&NODE),
                hex(&record(1))
            )]
        );

        // With existing rows, the rejected frame neither stores nor evicts.
        store
            .commit(&NODE, &record(2), &fixed_payload(200), 1, 2, 2)
            .await
            .unwrap();
        assert_eq!(
            store
                .commit(&NODE, &record(3), &fixed_payload(301), 1, 3, 3)
                .await
                .unwrap(),
            CommitOutcome::Rejected {
                payload_bytes: 301,
                max_bytes: 300,
            }
        );
        assert_eq!(store.pending_count().await.unwrap(), 1);
        assert_eq!(store.pending_bytes().await.unwrap(), 200);
        assert_eq!(
            store
                .next_pending()
                .await
                .unwrap()
                .expect("pending row")
                .record_id,
            record(2)
        );

        // A payload exactly equal to max_bytes is accepted and evicts the
        // older row so the cap holds.
        assert_eq!(
            store
                .commit(&NODE, &record(4), &fixed_payload(300), 1, 4, 4)
                .await
                .unwrap(),
            CommitOutcome::Stored {
                evicted: vec![EvictedRow {
                    node_id: NODE,
                    record_id: record(2),
                    reason: EvictionReason::MaxBytes,
                }],
            }
        );
        assert_eq!(store.pending_count().await.unwrap(), 1);
        assert_eq!(store.pending_bytes().await.unwrap(), 300);
        assert_eq!(
            store
                .next_pending()
                .await
                .unwrap()
                .expect("pending row")
                .record_id,
            record(4)
        );
    }

    #[tokio::test]
    async fn ack_marks_acked_at_ms_is_idempotent_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let payload = fixed_payload(16);
        {
            let mut store = open_store(&path, StoreCaps::default()).await;
            store
                .commit(&NODE, &record(2), &payload, 2001, 1000, 1001)
                .await
                .unwrap();
            assert!(store.ack(&NODE, &record(2), 5000).await.unwrap());
            // A second ack is a no-op: the first acked_at_ms wins.
            assert!(!store.ack(&NODE, &record(2), 9000).await.unwrap());
            // An ack for an unknown row is a no-op.
            assert!(!store.ack(&NODE, &record(9), 9000).await.unwrap());

            assert_eq!(store.pending_count().await.unwrap(), 0);
            assert_eq!(store.history_count().await.unwrap(), 1);
            assert_eq!(store.pending_bytes().await.unwrap(), 0);
            assert_eq!(store.history_bytes().await.unwrap(), payload.len());
            let history = store.history_rows().await.unwrap();
            assert_eq!(history.len(), 1);
            assert_eq!(history[0].acked_at_ms, Some(5000));
            assert_eq!(history[0].payload, payload);
            assert_eq!(history[0].temperature_centi_c, 2001);
            assert_eq!(history[0].received_at_ms, 1000);
            assert_eq!(history[0].committed_at_ms, 1001);
        }

        let store = open_store(&path, StoreCaps::default()).await;
        assert_eq!(store.pending_count().await.unwrap(), 0);
        assert_eq!(store.history_count().await.unwrap(), 1);
        let history = store.history_rows().await.unwrap();
        assert_eq!(history[0].record_id, record(2));
        assert_eq!(history[0].acked_at_ms, Some(5000));
        assert_eq!(history[0].payload, payload);
    }

    #[tokio::test]
    async fn history_row_cap_trims_oldest_acked_only_never_pending_and_logs_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let (logger, lines) = recording_logger();
        let mut store = Store::open(
            &path,
            caps_with_history(2, DEFAULT_HISTORY_MAX_BYTES),
            logger,
        )
        .await
        .unwrap();

        // Pending rows are never trimmed by the history caps.
        store
            .commit(&NODE, &record(10), b"p1", 1, 1, 1)
            .await
            .unwrap();
        store
            .commit(&NODE, &record(11), b"p2", 1, 2, 2)
            .await
            .unwrap();
        // Two acked rows fit the history row cap.
        store
            .commit(&NODE, &record(12), b"h1", 1, 3, 3)
            .await
            .unwrap();
        assert!(store.ack(&NODE, &record(12), 4000).await.unwrap());
        store
            .commit(&NODE, &record(13), b"h2", 1, 4, 4)
            .await
            .unwrap();
        assert!(store.ack(&NODE, &record(13), 5000).await.unwrap());
        assert!(lines.lock().unwrap().is_empty());

        // The third ack trims the oldest acked row and logs one line.
        store
            .commit(&NODE, &record(14), b"h3", 1, 5, 5)
            .await
            .unwrap();
        assert!(store.ack(&NODE, &record(14), 6000).await.unwrap());
        assert_eq!(
            *lines.lock().unwrap(),
            vec!["Trimmed local history rows=1 bytes=2".to_string()]
        );
        let pending = store.pending_rows().await.unwrap();
        assert_eq!(
            pending.iter().map(|row| row.record_id).collect::<Vec<_>>(),
            vec![record(10), record(11)]
        );
        let history = store.history_rows().await.unwrap();
        assert_eq!(
            history.iter().map(|row| row.record_id).collect::<Vec<_>>(),
            vec![record(13), record(14)]
        );

        // Trimming order is (acked_at_ms, seq), not commit or ack call order.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let mut store = open_store(&path, caps_with_history(1, DEFAULT_HISTORY_MAX_BYTES)).await;
        store
            .commit(&NODE, &record(1), b"r1", 1, 1, 1)
            .await
            .unwrap();
        store
            .commit(&NODE, &record(2), b"r2", 1, 2, 2)
            .await
            .unwrap();
        assert!(store.ack(&NODE, &record(2), 5000).await.unwrap());
        assert!(store.ack(&NODE, &record(1), 4000).await.unwrap());
        let history = store.history_rows().await.unwrap();
        assert_eq!(
            history.iter().map(|row| row.record_id).collect::<Vec<_>>(),
            vec![record(2)]
        );
    }

    #[tokio::test]
    async fn history_byte_cap_trims_oldest_acked_only_never_pending() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let (logger, lines) = recording_logger();
        let mut store = Store::open(
            &path,
            StoreCaps {
                max_history_rows: 100,
                max_history_bytes: 300,
                ..StoreCaps::default()
            },
            logger,
        )
        .await
        .unwrap();

        // Large pending rows do not count toward the history byte cap.
        store
            .commit(&NODE, &record(1), &fixed_payload(400), 1, 1, 1)
            .await
            .unwrap();
        store
            .commit(&NODE, &record(2), &fixed_payload(400), 1, 2, 2)
            .await
            .unwrap();

        store
            .commit(&NODE, &record(3), &fixed_payload(200), 1, 3, 3)
            .await
            .unwrap();
        assert!(store.ack(&NODE, &record(3), 100).await.unwrap());
        assert!(lines.lock().unwrap().is_empty());
        assert_eq!(store.history_bytes().await.unwrap(), 200);

        store
            .commit(&NODE, &record(4), &fixed_payload(200), 1, 4, 4)
            .await
            .unwrap();
        assert!(store.ack(&NODE, &record(4), 200).await.unwrap());
        assert_eq!(
            *lines.lock().unwrap(),
            vec!["Trimmed local history rows=1 bytes=200".to_string()]
        );
        assert_eq!(store.history_count().await.unwrap(), 1);
        assert_eq!(store.history_bytes().await.unwrap(), 200);
        assert_eq!(
            store
                .history_rows()
                .await
                .unwrap()
                .iter()
                .map(|row| row.record_id)
                .collect::<Vec<_>>(),
            vec![record(4)]
        );
        assert_eq!(store.pending_count().await.unwrap(), 2);
        assert_eq!(store.pending_bytes().await.unwrap(), 800);

        // A single acked row larger than the history byte cap is trimmed and
        // never touches pending rows.
        store
            .commit(&NODE, &record(5), &fixed_payload(301), 1, 5, 5)
            .await
            .unwrap();
        lines.lock().unwrap().clear();
        assert!(store.ack(&NODE, &record(5), 300).await.unwrap());
        assert_eq!(
            *lines.lock().unwrap(),
            vec!["Trimmed local history rows=2 bytes=501".to_string()]
        );
        assert_eq!(store.history_count().await.unwrap(), 0);
        assert_eq!(store.pending_count().await.unwrap(), 2);
        assert_eq!(store.pending_bytes().await.unwrap(), 800);
    }

    #[tokio::test]
    async fn startup_trims_history_and_preserves_pending() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let payload = fixed_payload(10);
        {
            let mut store =
                open_store(&path, caps_with_history(100, DEFAULT_HISTORY_MAX_BYTES)).await;
            for byte in 1..=2u8 {
                store
                    .commit(&NODE, &record(byte), &payload, 1, 1, 1)
                    .await
                    .unwrap();
            }
            for byte in 10..=17u8 {
                store
                    .commit(&NODE, &record(byte), &payload, 1, 2, 2)
                    .await
                    .unwrap();
                assert!(
                    store
                        .ack(&NODE, &record(byte), i64::from(byte))
                        .await
                        .unwrap()
                );
            }
            assert_eq!(store.history_count().await.unwrap(), 8);
        }

        let (logger, lines) = recording_logger();
        let store = Store::open(
            &path,
            caps_with_history(3, DEFAULT_HISTORY_MAX_BYTES),
            logger,
        )
        .await
        .unwrap();
        assert_eq!(
            *lines.lock().unwrap(),
            vec!["Trimmed local history rows=5 bytes=50".to_string()]
        );
        assert_eq!(store.history_count().await.unwrap(), 3);
        assert_eq!(store.history_bytes().await.unwrap(), 30);
        assert_eq!(
            store
                .history_rows()
                .await
                .unwrap()
                .iter()
                .map(|row| row.record_id)
                .collect::<Vec<_>>(),
            vec![record(15), record(16), record(17)]
        );
        assert_eq!(store.pending_count().await.unwrap(), 2);
        assert_eq!(store.pending_bytes().await.unwrap(), 20);
    }

    #[tokio::test]
    async fn pending_caps_apply_on_commit_after_reopen_with_smaller_caps() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        {
            let mut store = open_store(&path, caps_with_pending(10, DEFAULT_STORE_MAX_BYTES)).await;
            for byte in 1..=5u8 {
                store
                    .commit(&NODE, &record(byte), b"x", 1, 1, 1)
                    .await
                    .unwrap();
            }
        }

        let mut store = open_store(&path, caps_with_pending(2, DEFAULT_STORE_MAX_BYTES)).await;
        assert_eq!(store.pending_count().await.unwrap(), 5);
        let outcome = store
            .commit(&NODE, &record(6), b"x", 1, 1, 1)
            .await
            .unwrap();
        assert_eq!(
            outcome,
            CommitOutcome::Stored {
                evicted: (1..=4u8)
                    .map(|byte| EvictedRow {
                        node_id: NODE,
                        record_id: record(byte),
                        reason: EvictionReason::MaxRows,
                    })
                    .collect(),
            }
        );
        assert_eq!(store.pending_count().await.unwrap(), 2);
        assert_eq!(
            store
                .pending_rows()
                .await
                .unwrap()
                .iter()
                .map(|row| row.record_id)
                .collect::<Vec<_>>(),
            vec![record(5), record(6)]
        );
    }

    #[tokio::test]
    async fn oldest_pending_ordering_and_batch_selection() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let mut store = open_store(&path, StoreCaps::default()).await;

        // Ordering is by seq, not received_at_ms.
        for (byte, received) in [(30u8, 9000i64), (10, 1000), (20, 5000)] {
            store
                .commit(&NODE, &record(byte), b"x", 1, received, received)
                .await
                .unwrap();
        }
        let pending = store.pending_rows().await.unwrap();
        assert_eq!(
            pending.iter().map(|row| row.record_id).collect::<Vec<_>>(),
            vec![record(30), record(10), record(20)]
        );
        assert_eq!(
            store
                .next_pending()
                .await
                .unwrap()
                .expect("pending row")
                .record_id,
            record(30)
        );
        assert!(store.ack(&NODE, &record(30), 9500).await.unwrap());
        assert_eq!(
            store
                .next_pending()
                .await
                .unwrap()
                .expect("pending row")
                .record_id,
            record(10)
        );

        // A batch never mixes nodes and stays in seq order.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let mut store = open_store(&path, StoreCaps::default()).await;
        let other = [9u8; 16];
        for (node, byte) in [(NODE, 1u8), (other, 2), (NODE, 3), (NODE, 4), (other, 5)] {
            store
                .commit(&node, &record(byte), b"x", 1, 1, 1)
                .await
                .unwrap();
        }
        let batch = store.next_pending_batch(2).await.unwrap();
        assert_eq!(
            batch.iter().map(|row| row.record_id).collect::<Vec<_>>(),
            vec![record(1), record(3)]
        );
        assert!(batch.iter().all(|row| row.node_id == NODE));
        let full = store.next_pending_batch(16).await.unwrap();
        assert_eq!(
            full.iter().map(|row| row.record_id).collect::<Vec<_>>(),
            vec![record(1), record(3), record(4)]
        );
        for byte in [1u8, 3, 4] {
            assert!(store.ack(&NODE, &record(byte), 10).await.unwrap());
        }
        let next = store.next_pending_batch(16).await.unwrap();
        assert_eq!(
            next.iter().map(|row| row.record_id).collect::<Vec<_>>(),
            vec![record(2), record(5)]
        );
        assert!(next.iter().all(|row| row.node_id == other));
        for byte in [2u8, 5] {
            assert!(store.ack(&other, &record(byte), 20).await.unwrap());
        }
        assert!(store.next_pending_batch(16).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn config_request_rows_states_and_reopen_persistence() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let first_id;
        {
            let mut store = open_store(&path, StoreCaps::default()).await;
            let first = store
                .insert_config_request(&NODE, 0, 1, 5_000, 1000)
                .await
                .unwrap();
            first_id = first.id;
            assert_eq!(first.node_id, NODE);
            assert_eq!(first.base_revision, 0);
            assert_eq!(first.revision, 1);
            assert_eq!(first.interval_ms, 5_000);
            assert_eq!(first.state, ConfigRequestState::Pending);
            assert_eq!(first.detail, "");
            assert_eq!(first.created_at_ms, 1000);
            assert_eq!(first.updated_at_ms, 1000);

            let second = store
                .insert_config_request(&NODE, 1, 2, 10_000, 2000)
                .await
                .unwrap();
            let third = store
                .insert_config_request(&[2u8; 16], 0, 1, 1_000, 3000)
                .await
                .unwrap();
            assert!(second.id > first.id);
            assert!(third.id > second.id);

            assert_eq!(store.pending_config_requests().await.unwrap().len(), 3);
            assert!(
                store
                    .update_config_request(
                        first.id,
                        ConfigRequestState::Accepted,
                        "published",
                        4000
                    )
                    .await
                    .unwrap()
            );
            // Terminal rows are immutable.
            assert!(
                !store
                    .update_config_request(
                        first.id,
                        ConfigRequestState::RejectedStale,
                        "stale",
                        5000
                    )
                    .await
                    .unwrap()
            );
            assert!(
                store
                    .update_config_request(
                        second.id,
                        ConfigRequestState::Invalid,
                        "bad schema",
                        6000
                    )
                    .await
                    .unwrap()
            );
            assert!(
                !store
                    .update_config_request(9999, ConfigRequestState::Accepted, "missing", 7000)
                    .await
                    .unwrap()
            );

            let pending = store.pending_config_requests().await.unwrap();
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].id, third.id);
            let rows = store.config_requests().await.unwrap();
            assert_eq!(rows.len(), 3);
            assert_eq!(rows[0].id, first_id);
            assert_eq!(rows[0].state, ConfigRequestState::Accepted);
            assert_eq!(rows[0].detail, "published");
            assert_eq!(rows[0].created_at_ms, 1000);
            assert_eq!(rows[0].updated_at_ms, 4000);
            assert_eq!(rows[1].state, ConfigRequestState::Invalid);
            assert_eq!(rows[1].detail, "bad schema");
            assert_eq!(rows[1].updated_at_ms, 6000);
        }

        // Reopen keeps every request row, state, and detail.
        let mut store = open_store(&path, StoreCaps::default()).await;
        let rows = store.config_requests().await.unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].id, first_id);
        assert_eq!(rows[0].state, ConfigRequestState::Accepted);
        assert_eq!(rows[0].detail, "published");
        assert_eq!(rows[0].base_revision, 0);
        assert_eq!(rows[0].revision, 1);
        assert_eq!(rows[0].interval_ms, 5_000);
        assert_eq!(rows[0].created_at_ms, 1000);
        assert_eq!(rows[0].updated_at_ms, 4000);
        assert_eq!(rows[1].state, ConfigRequestState::Invalid);
        assert_eq!(rows[2].state, ConfigRequestState::Pending);
        assert_eq!(rows[2].detail, "");
        assert_eq!(rows[2].created_at_ms, 3000);
        assert_eq!(rows[2].updated_at_ms, 3000);
        let pending = store.pending_config_requests().await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, rows[2].id);
        assert!(
            store
                .update_config_request(pending[0].id, ConfigRequestState::Accepted, "ok", 8000)
                .await
                .unwrap()
        );
        assert!(store.pending_config_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn config_request_schema_rejects_invalid_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let mut store = open_store(&path, StoreCaps::default()).await;
        for (base_revision, revision, interval_ms) in
            [(-1i64, 1i64, 1000i64), (0, 0, 1000), (0, 1, 0)]
        {
            assert!(
                store
                    .insert_config_request(&NODE, base_revision, revision, interval_ms, 1000)
                    .await
                    .is_err(),
                "expected CHECK rejection for ({base_revision}, {revision}, {interval_ms})"
            );
        }
        assert!(store.config_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn config_state_keeps_latest_desired_and_applied_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let other = [2u8; 16];
        {
            let mut store = open_store(&path, StoreCaps::default()).await;
            assert!(
                store
                    .record_desired_config(&NODE, 3, 1000, 100)
                    .await
                    .unwrap()
            );
            let state = store
                .config_state_for(&NODE)
                .await
                .unwrap()
                .expect("config state");
            assert_eq!(state.desired_revision, Some(3));
            assert_eq!(state.desired_interval_ms, Some(1000));
            assert_eq!(state.applied_revision, None);
            assert_eq!(state.applied_interval_ms, None);
            assert_eq!(state.updated_at_ms, 100);

            // Older desired revision is ignored.
            assert!(
                !store
                    .record_desired_config(&NODE, 2, 500, 200)
                    .await
                    .unwrap()
            );
            // Equal or newer revision updates the cached desired config.
            assert!(
                store
                    .record_desired_config(&NODE, 3, 2000, 300)
                    .await
                    .unwrap()
            );
            assert!(
                store
                    .record_desired_config(&NODE, 4, 2500, 400)
                    .await
                    .unwrap()
            );

            assert!(
                store
                    .record_applied_config(&NODE, 3, 2000, 500)
                    .await
                    .unwrap()
            );
            let state = store
                .config_state_for(&NODE)
                .await
                .unwrap()
                .expect("config state");
            assert_eq!(state.desired_revision, Some(4));
            assert_eq!(state.desired_interval_ms, Some(2500));
            assert_eq!(state.applied_revision, Some(3));
            assert_eq!(state.applied_interval_ms, Some(2000));
            assert_eq!(state.updated_at_ms, 500);

            // Older applied revision is ignored; equal or newer updates.
            assert!(
                !store
                    .record_applied_config(&NODE, 2, 1000, 600)
                    .await
                    .unwrap()
            );
            assert!(
                store
                    .record_applied_config(&NODE, 4, 2500, 700)
                    .await
                    .unwrap()
            );

            // Nodes are independent.
            assert!(
                store
                    .record_desired_config(&other, 1, 1000, 800)
                    .await
                    .unwrap()
            );
            assert_eq!(store.config_state().await.unwrap().len(), 2);
        }

        let store = open_store(&path, StoreCaps::default()).await;
        let state = store
            .config_state_for(&NODE)
            .await
            .unwrap()
            .expect("config state");
        assert_eq!(state.desired_revision, Some(4));
        assert_eq!(state.desired_interval_ms, Some(2500));
        assert_eq!(state.applied_revision, Some(4));
        assert_eq!(state.applied_interval_ms, Some(2500));
        assert_eq!(state.updated_at_ms, 700);
        let all = store.config_state().await.unwrap();
        assert_eq!(all.len(), 2);
        assert!(all.iter().any(|row| row.node_id == other));
        assert!(store.config_state_for(&[3u8; 16]).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn compaction_shrinks_wasteful_store_with_pending_rows_intact_and_logs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let payload = fixed_payload(400);
        let caps = StoreCaps {
            max_pending_rows: 1_000,
            max_pending_bytes: DEFAULT_STORE_MAX_BYTES,
            max_history_rows: 5,
            max_history_bytes: DEFAULT_HISTORY_MAX_BYTES,
        };
        {
            let mut store = open_store(&path, caps).await;
            for index in 0..500u32 {
                store
                    .commit(
                        &NODE,
                        &record_index(index),
                        &payload,
                        1,
                        i64::from(index),
                        i64::from(index),
                    )
                    .await
                    .unwrap();
            }
            for index in 0..495u32 {
                assert!(
                    store
                        .ack(&NODE, &record_index(index), 10_000 + i64::from(index))
                        .await
                        .unwrap()
                );
            }
            assert_eq!(store.pending_count().await.unwrap(), 5);
            assert_eq!(store.history_count().await.unwrap(), 5);
            assert_eq!(store.live_payload_bytes().await.unwrap(), 4_000);
        }

        let before = std::fs::metadata(&path).unwrap().len();
        assert!(
            before > 4 * 4_000 + COMPACT_SLACK_BYTES,
            "probe store should be wasteful: {before} bytes"
        );

        let (logger, lines) = recording_logger();
        let store = Store::open(&path, caps, logger).await.unwrap();
        let after = std::fs::metadata(&path).unwrap().len();
        assert!(after < before, "before={before} after={after}");
        assert!(
            after < before / 2,
            "compaction must shrink the probe store: before={before} after={after}"
        );

        {
            let captured = lines.lock().unwrap();
            assert_eq!(captured.len(), 1, "lines were: {captured:?}");
            let prefix = format!("Compacted store {} from ", path.display());
            assert!(
                captured[0].starts_with(&prefix) && captured[0].ends_with(" bytes"),
                "unexpected compaction line: {}",
                captured[0]
            );
            let tokens = captured[0].split_whitespace().collect::<Vec<_>>();
            let logged_before = tokens[4].parse::<u64>().unwrap();
            let logged_after = tokens[6].parse::<u64>().unwrap();
            assert_eq!(logged_after, after);
            assert!(logged_after < logged_before);
            assert!(logged_before > 4 * 4_000 + COMPACT_SLACK_BYTES);
        }

        assert_eq!(store.schema_version().await.unwrap(), SCHEMA_VERSION);
        let pending = store.pending_rows().await.unwrap();
        assert_eq!(pending.len(), 5);
        assert_eq!(
            pending.iter().map(|row| row.record_id).collect::<Vec<_>>(),
            (495..500u32).map(record_index).collect::<Vec<_>>()
        );
        assert!(pending.iter().all(|row| row.payload == payload));
        let history = store.history_rows().await.unwrap();
        assert_eq!(history.len(), 5);
        assert_eq!(
            history.iter().map(|row| row.record_id).collect::<Vec<_>>(),
            (490..495u32).map(record_index).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn compaction_skips_compact_store_without_logging() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        {
            let mut store = open_store(&path, StoreCaps::default()).await;
            for byte in 1..=2u8 {
                store
                    .commit(&NODE, &record(byte), &fixed_payload(200), 1, 1, 1)
                    .await
                    .unwrap();
            }
        }
        let before = std::fs::metadata(&path).unwrap().len();
        let (logger, lines) = recording_logger();
        let store = Store::open(&path, StoreCaps::default(), logger)
            .await
            .unwrap();
        assert!(lines.lock().unwrap().is_empty());
        assert_eq!(std::fs::metadata(&path).unwrap().len(), before);
        assert_eq!(store.pending_count().await.unwrap(), 2);
    }

    #[tokio::test]
    async fn trim_history_is_a_noop_within_caps_and_logs_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let (logger, lines) = recording_logger();
        let mut store = Store::open(&path, StoreCaps::default(), logger)
            .await
            .unwrap();
        store
            .commit(&NODE, &record(1), b"x", 1, 1, 1)
            .await
            .unwrap();
        assert!(store.ack(&NODE, &record(1), 10).await.unwrap());
        lines.lock().unwrap().clear();
        assert_eq!(store.trim_history().await.unwrap(), (0, 0));
        assert!(lines.lock().unwrap().is_empty());
    }
}
