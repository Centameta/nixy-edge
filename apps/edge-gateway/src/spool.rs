//! Durable gateway spool backed by embedded Turso.
//!
//! The spool stores every valid version-1 telemetry frame received from a node
//! until the fleet server acknowledges its durable commit. Rows are keyed by
//! the source-assigned `(node_id, record_id)` pair so replayed frames
//! deduplicate without a clock. A row cap and a payload-byte cap evict the
//! oldest rows by insertion sequence in the same transaction as the insert,
//! and [`Spool::compact`] reclaims freed pages with `VACUUM`. Batched delivery
//! selects the lowest-`seq` rows for the oldest row's node with
//! [`Spool::next_pending_batch`].

use std::error::Error;
use std::fmt;
use std::path::{Path, PathBuf};

use turso::{Builder, Connection, Database};

/// Spool schema version recorded in `PRAGMA user_version`.
pub const SCHEMA_VERSION: u32 = 1;

/// Creates the spool table exactly as specified by the M1 durable replay plan.
const CREATE_SPOOL_SQL: &str = "\
CREATE TABLE IF NOT EXISTS spool (
    seq             INTEGER PRIMARY KEY AUTOINCREMENT,
    node_id         BLOB    NOT NULL CHECK (length(node_id) = 16),
    record_id       BLOB    NOT NULL CHECK (length(record_id) = 16),
    payload         BLOB    NOT NULL,
    received_at_ms  INTEGER NOT NULL,
    committed_at_ms INTEGER NOT NULL,
    UNIQUE (node_id, record_id)
)";

/// Outcome of a [`Spool::commit`] call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitOutcome {
    /// The row was inserted as a new pending record.
    Stored {
        /// Oldest rows evicted in the same transaction to keep the spool
        /// within `max_rows` and `max_bytes`, in eviction order.
        evicted: Vec<EvictedRow>,
    },
    /// A row with the same `(node_id, record_id)` already existed; the
    /// original row, payload, and timestamps were kept.
    Duplicate,
    /// The new payload alone exceeds `max_bytes`; the row was deleted in the
    /// same transaction and nothing was stored or evicted.
    Rejected {
        /// Size of the rejected payload in bytes.
        payload_bytes: usize,
        /// Configured payload-byte cap.
        max_bytes: usize,
    },
}

/// Capacity cap that caused an eviction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvictionReason {
    /// The row cap (`COUNT(*) <= max_rows`) was exceeded.
    MaxRows,
    /// The payload-byte cap (`SUM(length(payload)) <= max_bytes`) was
    /// exceeded.
    MaxBytes,
}

/// Identity and cause of a row evicted to keep the spool within its caps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EvictedRow {
    /// Node that originated the evicted record.
    pub node_id: [u8; 16],
    /// Source-assigned record ID of the evicted record.
    pub record_id: [u8; 16],
    /// Cap whose enforcement evicted this row.
    pub reason: EvictionReason,
}

/// A pending spool row in insertion order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpoolRow {
    /// Node that originated the record.
    pub node_id: [u8; 16],
    /// Source-assigned record ID.
    pub record_id: [u8; 16],
    /// Exact version-1 telemetry frame bytes to replay unchanged.
    pub payload: Vec<u8>,
    /// Gateway UTC wall clock when the sample arrived, in Unix milliseconds.
    pub received_at_ms: i64,
    /// Gateway UTC wall clock just before the insert committed, in Unix
    /// milliseconds.
    pub committed_at_ms: i64,
}

/// Error returned by [`Spool`] operations.
///
/// Every variant's [`fmt::Display`] output names the spool path.
#[derive(Debug)]
pub enum SpoolError {
    /// The spool file's parent directory does not exist.
    MissingParent {
        /// Spool file that was requested.
        path: PathBuf,
        /// Parent directory that is missing or is not a directory.
        parent: PathBuf,
    },
    /// The spool path cannot be represented as UTF-8 for the Turso builder.
    NonUtf8Path {
        /// Spool file that was requested.
        path: PathBuf,
    },
    /// The spool configuration is invalid; `max_rows` must be greater than zero.
    InvalidMaxRows {
        /// Spool file that was requested.
        path: PathBuf,
        /// Rejected row cap.
        max_rows: usize,
    },
    /// The spool configuration is invalid; `max_bytes` must be greater than
    /// zero.
    InvalidMaxBytes {
        /// Spool file that was requested.
        path: PathBuf,
        /// Rejected payload-byte cap.
        max_bytes: usize,
    },
    /// Turso could not open or create the database file.
    Open {
        /// Spool file that was requested.
        path: PathBuf,
        /// Underlying Turso error.
        source: turso::Error,
    },
    /// The database file uses a schema version newer than this binary knows.
    UnsupportedSchema {
        /// Spool file that was opened.
        path: PathBuf,
        /// Schema version stored in `PRAGMA user_version`.
        found: u32,
        /// Highest schema version compiled into this binary.
        supported: u32,
    },
    /// A stored row did not have the expected column type or shape.
    CorruptRow {
        /// Spool file that was opened.
        path: PathBuf,
        /// Column or pragma whose value was invalid.
        column: &'static str,
    },
    /// A SQL statement failed.
    Sqlite {
        /// Spool file the statement targeted.
        path: PathBuf,
        /// Underlying Turso error.
        source: turso::Error,
    },
}

impl fmt::Display for SpoolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingParent { path, parent } => write!(
                f,
                "failed to open spool at {}: parent directory {} does not exist",
                path.display(),
                parent.display()
            ),
            Self::NonUtf8Path { path } => write!(
                f,
                "failed to open spool at {}: path is not valid UTF-8",
                path.display()
            ),
            Self::InvalidMaxRows { path, max_rows } => write!(
                f,
                "spool at {} requires max_rows greater than zero, got {max_rows}",
                path.display()
            ),
            Self::InvalidMaxBytes { path, max_bytes } => write!(
                f,
                "spool at {} requires max_bytes greater than zero, got {max_bytes}",
                path.display()
            ),
            Self::Open { path, source } => {
                write!(f, "failed to open spool at {}: {source}", path.display())
            }
            Self::UnsupportedSchema {
                path,
                found,
                supported,
            } => write!(
                f,
                "spool at {} has schema version {found}, newer than the supported version {supported}",
                path.display()
            ),
            Self::CorruptRow { path, column } => write!(
                f,
                "spool at {} has an invalid {column} value",
                path.display()
            ),
            Self::Sqlite { path, source } => {
                write!(f, "spool operation at {} failed: {source}", path.display())
            }
        }
    }
}

impl Error for SpoolError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Open { source, .. } | Self::Sqlite { source, .. } => Some(source),
            Self::MissingParent { .. }
            | Self::NonUtf8Path { .. }
            | Self::InvalidMaxRows { .. }
            | Self::InvalidMaxBytes { .. }
            | Self::UnsupportedSchema { .. }
            | Self::CorruptRow { .. } => None,
        }
    }
}

/// A durable pending-record spool on a local Turso database file.
///
/// One value owns the database handle and connection. Callers keep the spool
/// on a single task; no locking is needed.
#[derive(Debug)]
pub struct Spool {
    _db: Database,
    conn: Connection,
    path: PathBuf,
    max_rows: usize,
    max_bytes: usize,
}

impl Spool {
    /// Opens or creates the spool at `path` with a row cap of `max_rows` and a
    /// payload-byte cap of `max_bytes`.
    ///
    /// The schema is created idempotently and `PRAGMA user_version` is set to
    /// [`SCHEMA_VERSION`]. A file whose `user_version` is greater than
    /// [`SCHEMA_VERSION`] is rejected. `max_rows` and `max_bytes` must be
    /// greater than zero. Turso's experimental vacuum feature is enabled so
    /// [`Spool::compact`] can reclaim freed pages.
    ///
    /// # Errors
    ///
    /// Returns [`SpoolError::InvalidMaxRows`] when `max_rows` is zero,
    /// [`SpoolError::InvalidMaxBytes`] when `max_bytes` is zero,
    /// [`SpoolError::MissingParent`] when the parent directory does not exist,
    /// [`SpoolError::NonUtf8Path`] when the path is not valid UTF-8,
    /// [`SpoolError::Open`] when Turso cannot open or create the file,
    /// [`SpoolError::UnsupportedSchema`] when `user_version` is newer than
    /// this binary supports, and [`SpoolError::Sqlite`] when configuring the
    /// schema fails.
    pub async fn open(
        path: impl AsRef<Path>,
        max_rows: usize,
        max_bytes: usize,
    ) -> Result<Self, SpoolError> {
        let path = path.as_ref().to_path_buf();
        if max_rows == 0 {
            return Err(SpoolError::InvalidMaxRows { path, max_rows });
        }
        if max_bytes == 0 {
            return Err(SpoolError::InvalidMaxBytes { path, max_bytes });
        }
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
            && !parent.is_dir()
        {
            return Err(SpoolError::MissingParent {
                parent: parent.to_path_buf(),
                path,
            });
        }
        let Some(path_str) = path.to_str() else {
            return Err(SpoolError::NonUtf8Path { path });
        };
        let db = Builder::new_local(path_str)
            .experimental_vacuum(true)
            .build()
            .await
            .map_err(|source| SpoolError::Open {
                path: path.clone(),
                source,
            })?;
        let conn = db.connect().map_err(|source| SpoolError::Open {
            path: path.clone(),
            source,
        })?;
        let spool = Self {
            _db: db,
            conn,
            path,
            max_rows,
            max_bytes,
        };
        spool.initialize().await?;
        Ok(spool)
    }

    async fn initialize(&self) -> Result<(), SpoolError> {
        let version = self.schema_version().await?;
        if version > SCHEMA_VERSION {
            return Err(SpoolError::UnsupportedSchema {
                path: self.path.clone(),
                found: version,
                supported: SCHEMA_VERSION,
            });
        }
        self.conn
            .execute(CREATE_SPOOL_SQL, ())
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

    /// Returns the spool file path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the configured maximum number of rows.
    pub fn max_rows(&self) -> usize {
        self.max_rows
    }

    /// Returns the configured payload-byte cap.
    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Returns the schema version stored in `PRAGMA user_version`.
    ///
    /// # Errors
    ///
    /// Returns [`SpoolError::Sqlite`] when the pragma cannot be read or
    /// [`SpoolError::CorruptRow`] when its value is not an unsigned integer.
    pub async fn schema_version(&self) -> Result<u32, SpoolError> {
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
            return Err(SpoolError::CorruptRow {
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
            .ok_or_else(|| SpoolError::CorruptRow {
                path: self.path.clone(),
                column: "user_version",
            })?;
        u32::try_from(version).map_err(|_| SpoolError::CorruptRow {
            path: self.path.clone(),
            column: "user_version",
        })
    }

    /// Commits one version-1 telemetry frame to the spool.
    ///
    /// `INSERT OR IGNORE` makes the insert idempotent on `(node_id, record_id)`:
    /// a duplicate keeps the original row, payload, and timestamps and returns
    /// [`CommitOutcome::Duplicate`] without evicting anything. A payload larger
    /// than `max_bytes` is deleted in the same transaction and returned as
    /// [`CommitOutcome::Rejected`] without storing or evicting anything. When
    /// the new row would push the spool past `max_rows` or
    /// `SUM(length(payload))` past `max_bytes`, the oldest rows by `seq` are
    /// deleted in the same transaction until both caps hold and returned in
    /// eviction order with the cap that caused each eviction.
    ///
    /// # Errors
    ///
    /// Returns [`SpoolError::Sqlite`] when the transaction fails or
    /// [`SpoolError::CorruptRow`] when a count, byte total, or stored column
    /// cannot be read.
    pub async fn commit(
        &mut self,
        node_id: &[u8; 16],
        record_id: &[u8; 16],
        payload: &[u8],
        received_at_ms: i64,
        committed_at_ms: i64,
    ) -> Result<CommitOutcome, SpoolError> {
        let path = &self.path;
        let max_rows = i64::try_from(self.max_rows).unwrap_or(i64::MAX);
        let max_bytes = i64::try_from(self.max_bytes).unwrap_or(i64::MAX);
        let tx = self
            .conn
            .transaction()
            .await
            .map_err(|source| sqlite_error(path, source))?;
        let inserted = tx
            .execute(
                "INSERT OR IGNORE INTO spool \
                 (node_id, record_id, payload, received_at_ms, committed_at_ms) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                (
                    node_id.to_vec(),
                    record_id.to_vec(),
                    payload.to_vec(),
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
        if payload_bytes > self.max_bytes {
            tx.execute(
                "DELETE FROM spool WHERE node_id = ?1 AND record_id = ?2",
                (node_id.to_vec(), record_id.to_vec()),
            )
            .await
            .map_err(|source| sqlite_error(path, source))?;
            tx.commit()
                .await
                .map_err(|source| sqlite_error(path, source))?;
            return Ok(CommitOutcome::Rejected {
                payload_bytes,
                max_bytes: self.max_bytes,
            });
        }
        let mut evicted = Vec::new();
        let count = count_rows(&tx, path).await?;
        if count > max_rows {
            evict_oldest(
                &tx,
                path,
                count - max_rows,
                EvictionReason::MaxRows,
                &mut evicted,
            )
            .await?;
        }
        evict_oldest_for_bytes(&tx, path, max_bytes, &mut evicted).await?;
        tx.commit()
            .await
            .map_err(|source| sqlite_error(path, source))?;
        Ok(CommitOutcome::Stored { evicted })
    }

    /// Returns the pending row with the lowest `seq`, or `None` when empty.
    ///
    /// # Errors
    ///
    /// Returns [`SpoolError::Sqlite`] when the query fails or
    /// [`SpoolError::CorruptRow`] when a stored column has an unexpected type
    /// or length.
    pub async fn next_pending(&self) -> Result<Option<SpoolRow>, SpoolError> {
        let mut rows = self
            .conn
            .query(
                "SELECT node_id, record_id, payload, received_at_ms, committed_at_ms \
                 FROM spool ORDER BY seq LIMIT 1",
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
        Ok(Some(decode_row(&row, &self.path)?))
    }

    /// Returns up to `limit` pending rows with the lowest `seq` for the node of
    /// the oldest pending row, in `seq` order.
    ///
    /// An acknowledgment names one node, so a batch never mixes nodes: the
    /// oldest pending row chooses the node and later rows for other nodes are
    /// skipped. An empty spool yields an empty batch.
    ///
    /// # Errors
    ///
    /// Returns [`SpoolError::Sqlite`] when the query fails or
    /// [`SpoolError::CorruptRow`] when a stored column has an unexpected type
    /// or length.
    pub async fn next_pending_batch(&self, limit: usize) -> Result<Vec<SpoolRow>, SpoolError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut rows = self
            .conn
            .query(
                "SELECT node_id, record_id, payload, received_at_ms, committed_at_ms \
                 FROM spool \
                 WHERE node_id = (SELECT node_id FROM spool ORDER BY seq LIMIT 1) \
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
            batch.push(decode_row(&row, &self.path)?);
        }
        Ok(batch)
    }

    /// Deletes the row keyed by `(node_id, record_id)`.
    ///
    /// Returns `true` when a row was deleted and `false` when no row matched,
    /// so an acknowledgment for a row that is no longer present is ignored.
    ///
    /// # Errors
    ///
    /// Returns [`SpoolError::Sqlite`] when the delete fails.
    pub async fn delete(
        &mut self,
        node_id: &[u8; 16],
        record_id: &[u8; 16],
    ) -> Result<bool, SpoolError> {
        let deleted = self
            .conn
            .execute(
                "DELETE FROM spool WHERE node_id = ?1 AND record_id = ?2",
                (node_id.to_vec(), record_id.to_vec()),
            )
            .await
            .map_err(|source| self.sqlite_error(source))?;
        Ok(deleted > 0)
    }

    /// Returns the number of rows currently stored in the spool.
    ///
    /// # Errors
    ///
    /// Returns [`SpoolError::Sqlite`] when the count fails or
    /// [`SpoolError::CorruptRow`] when the count cannot be represented.
    pub async fn len(&self) -> Result<usize, SpoolError> {
        let count = count_rows(&self.conn, &self.path).await?;
        usize::try_from(count).map_err(|_| SpoolError::CorruptRow {
            path: self.path.clone(),
            column: "count",
        })
    }

    /// Returns the total payload bytes stored in the spool
    /// (`SUM(length(payload))`), the quantity bounded by `max_bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`SpoolError::Sqlite`] when the sum fails or
    /// [`SpoolError::CorruptRow`] when the total cannot be represented.
    pub async fn payload_bytes(&self) -> Result<usize, SpoolError> {
        let bytes = payload_bytes_total(&self.conn, &self.path).await?;
        usize::try_from(bytes).map_err(|_| SpoolError::CorruptRow {
            path: self.path.clone(),
            column: "payload_bytes",
        })
    }

    /// Reclaims free pages with `VACUUM`.
    ///
    /// Requires the vacuum feature enabled in [`Spool::open`]. After deletes
    /// the file keeps its high-water-mark length until this runs.
    ///
    /// # Errors
    ///
    /// Returns [`SpoolError::Sqlite`] when `VACUUM` fails.
    pub async fn compact(&mut self) -> Result<(), SpoolError> {
        self.conn
            .execute("VACUUM", ())
            .await
            .map_err(|source| self.sqlite_error(source))?;
        Ok(())
    }

    fn sqlite_error(&self, source: turso::Error) -> SpoolError {
        SpoolError::Sqlite {
            path: self.path.clone(),
            source,
        }
    }
}

fn sqlite_error(path: &Path, source: turso::Error) -> SpoolError {
    SpoolError::Sqlite {
        path: path.to_path_buf(),
        source,
    }
}

async fn count_rows(conn: &Connection, path: &Path) -> Result<i64, SpoolError> {
    let mut rows = conn
        .query("SELECT COUNT(*) FROM spool", ())
        .await
        .map_err(|source| sqlite_error(path, source))?;
    let row = rows
        .next()
        .await
        .map_err(|source| sqlite_error(path, source))?;
    let Some(row) = row else {
        return Err(SpoolError::CorruptRow {
            path: path.to_path_buf(),
            column: "count",
        });
    };
    integer(&row, 0, path, "count")
}

async fn payload_bytes_total(conn: &Connection, path: &Path) -> Result<i64, SpoolError> {
    let mut rows = conn
        .query("SELECT COALESCE(SUM(length(payload)), 0) FROM spool", ())
        .await
        .map_err(|source| sqlite_error(path, source))?;
    let row = rows
        .next()
        .await
        .map_err(|source| sqlite_error(path, source))?;
    let Some(row) = row else {
        return Err(SpoolError::CorruptRow {
            path: path.to_path_buf(),
            column: "payload_bytes",
        });
    };
    integer(&row, 0, path, "payload_bytes")
}

async fn evict_oldest(
    conn: &Connection,
    path: &Path,
    count: i64,
    reason: EvictionReason,
    evicted: &mut Vec<EvictedRow>,
) -> Result<(), SpoolError> {
    if count <= 0 {
        return Ok(());
    }
    {
        let mut rows = conn
            .query(
                "SELECT node_id, record_id FROM spool ORDER BY seq LIMIT ?1",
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
        "DELETE FROM spool WHERE seq IN (SELECT seq FROM spool ORDER BY seq LIMIT ?1)",
        (count,),
    )
    .await
    .map_err(|source| sqlite_error(path, source))?;
    Ok(())
}

async fn evict_oldest_for_bytes(
    conn: &Connection,
    path: &Path,
    max_bytes: i64,
    evicted: &mut Vec<EvictedRow>,
) -> Result<(), SpoolError> {
    let mut total = payload_bytes_total(conn, path).await?;
    if total <= max_bytes {
        return Ok(());
    }
    let mut count = 0i64;
    {
        let mut rows = conn
            .query(
                "SELECT node_id, record_id, length(payload) FROM spool ORDER BY seq",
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
            "DELETE FROM spool WHERE seq IN (SELECT seq FROM spool ORDER BY seq LIMIT ?1)",
            (count,),
        )
        .await
        .map_err(|source| sqlite_error(path, source))?;
    }
    Ok(())
}

fn decode_row(row: &turso::Row, path: &Path) -> Result<SpoolRow, SpoolError> {
    Ok(SpoolRow {
        node_id: blob_id(row, 0, path, "node_id")?,
        record_id: blob_id(row, 1, path, "record_id")?,
        payload: blob(row, 2, path, "payload")?,
        received_at_ms: integer(row, 3, path, "received_at_ms")?,
        committed_at_ms: integer(row, 4, path, "committed_at_ms")?,
    })
}

fn blob_id(
    row: &turso::Row,
    index: usize,
    path: &Path,
    column: &'static str,
) -> Result<[u8; 16], SpoolError> {
    let value = row
        .get_value(index)
        .map_err(|source| sqlite_error(path, source))?;
    let Some(bytes) = value.as_blob() else {
        return Err(SpoolError::CorruptRow {
            path: path.to_path_buf(),
            column,
        });
    };
    bytes
        .as_slice()
        .try_into()
        .map_err(|_| SpoolError::CorruptRow {
            path: path.to_path_buf(),
            column,
        })
}

fn blob(
    row: &turso::Row,
    index: usize,
    path: &Path,
    column: &'static str,
) -> Result<Vec<u8>, SpoolError> {
    let value = row
        .get_value(index)
        .map_err(|source| sqlite_error(path, source))?;
    value
        .as_blob()
        .cloned()
        .ok_or_else(|| SpoolError::CorruptRow {
            path: path.to_path_buf(),
            column,
        })
}

fn integer(
    row: &turso::Row,
    index: usize,
    path: &Path,
    column: &'static str,
) -> Result<i64, SpoolError> {
    let value = row
        .get_value(index)
        .map_err(|source| sqlite_error(path, source))?;
    value
        .as_integer()
        .copied()
        .ok_or_else(|| SpoolError::CorruptRow {
            path: path.to_path_buf(),
            column,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use wire_protocol::{Message, NodeId, Reading, RecordId, encode};

    const NODE: [u8; 16] = [1; 16];

    fn record(byte: u8) -> [u8; 16] {
        [byte; 16]
    }

    fn telemetry_payload(record_byte: u8, temperature_centi_c: i16) -> Vec<u8> {
        let reading = Reading {
            node: NodeId(NODE),
            record: RecordId(record(record_byte)),
            temperature_centi_c,
        };
        let mut buffer = [0u8; 64];
        encode(&Message::Telemetry(reading), &mut buffer)
            .expect("telemetry fits in 64 bytes")
            .to_vec()
    }

    /// Large byte cap so row-cap tests are not affected by the byte cap.
    const TEST_MAX_BYTES: usize = 16 * 1024 * 1024;

    async fn open_spool(dir: &tempfile::TempDir, max_rows: usize) -> Spool {
        open_spool_with(dir, max_rows, TEST_MAX_BYTES).await
    }

    async fn open_spool_with(dir: &tempfile::TempDir, max_rows: usize, max_bytes: usize) -> Spool {
        Spool::open(dir.path().join("spool.db"), max_rows, max_bytes)
            .await
            .expect("spool opens")
    }

    #[tokio::test]
    async fn commit_stores_row_and_next_pending_returns_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut spool = open_spool(&dir, 10).await;
        let payload = telemetry_payload(2, 2001);

        let outcome = spool
            .commit(&NODE, &record(2), &payload, 1000, 1001)
            .await
            .unwrap();
        assert_eq!(outcome, CommitOutcome::Stored { evicted: vec![] });
        assert_eq!(spool.len().await.unwrap(), 1);
        assert_eq!(spool.schema_version().await.unwrap(), SCHEMA_VERSION);

        let row = spool.next_pending().await.unwrap().expect("row present");
        assert_eq!(row.node_id, NODE);
        assert_eq!(row.record_id, record(2));
        assert_eq!(row.payload, payload);
        assert_eq!(row.received_at_ms, 1000);
        assert_eq!(row.committed_at_ms, 1001);
    }

    #[tokio::test]
    async fn duplicate_commit_keeps_original_row_and_timestamps() {
        let dir = tempfile::tempdir().unwrap();
        let mut spool = open_spool(&dir, 10).await;
        let original = telemetry_payload(2, 2001);
        let replacement = telemetry_payload(2, -5);

        assert_eq!(
            spool
                .commit(&NODE, &record(2), &original, 1000, 1001)
                .await
                .unwrap(),
            CommitOutcome::Stored { evicted: vec![] }
        );
        assert_eq!(
            spool
                .commit(&NODE, &record(2), &replacement, 5000, 6000)
                .await
                .unwrap(),
            CommitOutcome::Duplicate
        );
        assert_eq!(spool.len().await.unwrap(), 1);
        let row = spool.next_pending().await.unwrap().expect("row present");
        assert_eq!(row.payload, original);
        assert_eq!(row.received_at_ms, 1000);
        assert_eq!(row.committed_at_ms, 1001);
    }

    #[tokio::test]
    async fn next_pending_returns_rows_in_insertion_order() {
        let dir = tempfile::tempdir().unwrap();
        let mut spool = open_spool(&dir, 10).await;
        for byte in [3u8, 1, 2] {
            spool
                .commit(&NODE, &record(byte), &telemetry_payload(byte, 2000), 10, 20)
                .await
                .unwrap();
        }

        assert_eq!(
            spool.next_pending().await.unwrap().unwrap().record_id,
            record(3)
        );
        assert!(spool.delete(&NODE, &record(3)).await.unwrap());
        assert_eq!(
            spool.next_pending().await.unwrap().unwrap().record_id,
            record(1)
        );
        assert!(spool.delete(&NODE, &record(1)).await.unwrap());
        assert_eq!(
            spool.next_pending().await.unwrap().unwrap().record_id,
            record(2)
        );
        assert!(spool.delete(&NODE, &record(2)).await.unwrap());
        assert_eq!(spool.next_pending().await.unwrap(), None);
        assert_eq!(spool.len().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn next_pending_batch_selects_lowest_seq_rows_for_the_oldest_node() {
        let dir = tempfile::tempdir().unwrap();
        let mut spool = open_spool(&dir, 10).await;
        let other = [9u8; 16];
        let committed = [(NODE, 1u8), (other, 2), (NODE, 3), (NODE, 4), (other, 5)];
        for (node, byte) in committed {
            spool
                .commit(
                    &node,
                    &record(byte),
                    &telemetry_payload(byte, 2000),
                    i64::from(byte),
                    i64::from(byte) + 10,
                )
                .await
                .unwrap();
        }

        // Up to limit rows for the oldest row's node, in seq order.
        let batch = spool.next_pending_batch(2).await.unwrap();
        assert_eq!(
            batch.iter().map(|row| row.record_id).collect::<Vec<_>>(),
            vec![record(1), record(3)]
        );
        assert!(batch.iter().all(|row| row.node_id == NODE));
        assert_eq!(batch[0].payload, telemetry_payload(1, 2000));
        assert_eq!(batch[0].received_at_ms, 1);
        assert_eq!(batch[0].committed_at_ms, 11);
        assert_eq!(batch[1].payload, telemetry_payload(3, 2000));

        let full = spool.next_pending_batch(16).await.unwrap();
        assert_eq!(
            full.iter().map(|row| row.record_id).collect::<Vec<_>>(),
            vec![record(1), record(3), record(4)]
        );

        // Deleting the oldest node's rows moves the batch to the next node.
        for byte in [1u8, 3, 4] {
            assert!(spool.delete(&NODE, &record(byte)).await.unwrap());
        }
        let next = spool.next_pending_batch(16).await.unwrap();
        assert_eq!(
            next.iter().map(|row| row.record_id).collect::<Vec<_>>(),
            vec![record(2), record(5)]
        );
        assert!(next.iter().all(|row| row.node_id == other));
        assert_eq!(
            spool
                .next_pending_batch(1)
                .await
                .unwrap()
                .iter()
                .map(|row| row.record_id)
                .collect::<Vec<_>>(),
            vec![record(2)]
        );

        for byte in [2u8, 5] {
            assert!(spool.delete(&other, &record(byte)).await.unwrap());
        }
        assert!(spool.next_pending_batch(16).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn delete_by_key_removes_only_the_matching_row() {
        let dir = tempfile::tempdir().unwrap();
        let mut spool = open_spool(&dir, 10).await;
        spool
            .commit(&NODE, &record(1), &telemetry_payload(1, 2000), 10, 20)
            .await
            .unwrap();
        spool
            .commit(&NODE, &record(2), &telemetry_payload(2, 2000), 10, 20)
            .await
            .unwrap();

        assert!(spool.delete(&NODE, &record(1)).await.unwrap());
        assert_eq!(spool.len().await.unwrap(), 1);
        assert_eq!(
            spool.next_pending().await.unwrap().unwrap().record_id,
            record(2)
        );
        assert!(!spool.delete(&NODE, &record(1)).await.unwrap());
        assert!(!spool.delete(&[9; 16], &record(2)).await.unwrap());
        assert_eq!(spool.len().await.unwrap(), 1);
    }

    #[tokio::test]
    async fn eviction_drops_oldest_rows_and_bounds_length() {
        let dir = tempfile::tempdir().unwrap();
        let mut spool = open_spool(&dir, 2).await;

        assert_eq!(
            spool
                .commit(&NODE, &record(1), &telemetry_payload(1, 2000), 1, 1)
                .await
                .unwrap(),
            CommitOutcome::Stored { evicted: vec![] }
        );
        assert_eq!(
            spool
                .commit(&NODE, &record(2), &telemetry_payload(2, 2000), 2, 2)
                .await
                .unwrap(),
            CommitOutcome::Stored { evicted: vec![] }
        );
        assert_eq!(
            spool
                .commit(&NODE, &record(3), &telemetry_payload(3, 2000), 3, 3)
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
        assert_eq!(spool.len().await.unwrap(), 2);
        assert_eq!(
            spool.next_pending().await.unwrap().unwrap().record_id,
            record(2)
        );

        // A duplicate insert at capacity never evicts.
        assert_eq!(
            spool
                .commit(&NODE, &record(2), &telemetry_payload(2, -9), 9, 9)
                .await
                .unwrap(),
            CommitOutcome::Duplicate
        );
        assert_eq!(spool.len().await.unwrap(), 2);
        assert_eq!(
            spool.next_pending().await.unwrap().unwrap().record_id,
            record(2)
        );

        // Committing many rows keeps the length bounded to the newest rows.
        for byte in 4..=8u8 {
            spool
                .commit(&NODE, &record(byte), &telemetry_payload(byte, 2000), 10, 10)
                .await
                .unwrap();
        }
        assert_eq!(spool.len().await.unwrap(), 2);
        assert_eq!(
            spool.next_pending().await.unwrap().unwrap().record_id,
            record(7)
        );
        assert!(spool.delete(&NODE, &record(7)).await.unwrap());
        assert_eq!(
            spool.next_pending().await.unwrap().unwrap().record_id,
            record(8)
        );
    }

    #[tokio::test]
    async fn eviction_reports_every_row_removed_after_reopening_with_smaller_cap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spool.db");
        {
            let mut spool = Spool::open(&path, 10, TEST_MAX_BYTES).await.unwrap();
            for byte in 1..=5u8 {
                spool
                    .commit(&NODE, &record(byte), &telemetry_payload(byte, 2000), 1, 1)
                    .await
                    .unwrap();
            }
        }

        let mut spool = Spool::open(&path, 2, TEST_MAX_BYTES).await.unwrap();
        let outcome = spool
            .commit(&NODE, &record(6), &telemetry_payload(6, 2000), 1, 1)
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
        assert_eq!(spool.len().await.unwrap(), 2);
        assert_eq!(
            spool.next_pending().await.unwrap().unwrap().record_id,
            record(5)
        );
    }

    #[tokio::test]
    async fn reopen_persists_committed_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spool.db");
        let first = telemetry_payload(1, 2001);
        let second = telemetry_payload(2, 2002);
        {
            let mut spool = Spool::open(&path, 10, TEST_MAX_BYTES).await.unwrap();
            spool
                .commit(&NODE, &record(1), &first, 10, 11)
                .await
                .unwrap();
            spool
                .commit(&NODE, &record(2), &second, 20, 21)
                .await
                .unwrap();
        }

        let spool = Spool::open(&path, 10, TEST_MAX_BYTES).await.unwrap();
        assert_eq!(spool.schema_version().await.unwrap(), SCHEMA_VERSION);
        assert_eq!(spool.len().await.unwrap(), 2);
        let row = spool.next_pending().await.unwrap().unwrap();
        assert_eq!(row.record_id, record(1));
        assert_eq!(row.payload, first);
        assert_eq!(row.received_at_ms, 10);
        assert_eq!(row.committed_at_ms, 11);
    }

    #[tokio::test]
    async fn newer_schema_version_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spool.db");
        {
            let _spool = Spool::open(&path, 10, TEST_MAX_BYTES).await.unwrap();
        }
        {
            let db = Builder::new_local(path.to_str().unwrap())
                .build()
                .await
                .unwrap();
            let conn = db.connect().unwrap();
            conn.execute("PRAGMA user_version = 2", ()).await.unwrap();
        }

        let error = Spool::open(&path, 10, TEST_MAX_BYTES).await.unwrap_err();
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
    async fn open_errors_name_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing").join("spool.db");
        let error = Spool::open(&missing, 10, TEST_MAX_BYTES).await.unwrap_err();
        assert!(
            error.to_string().contains(missing.to_str().unwrap()),
            "error did not name the path: {error}"
        );

        let zero = dir.path().join("spool.db");
        let error = Spool::open(&zero, 0, TEST_MAX_BYTES).await.unwrap_err();
        assert!(
            error.to_string().contains(zero.to_str().unwrap()),
            "error did not name the path: {error}"
        );

        let error = Spool::open(&zero, 10, 0).await.unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains(zero.to_str().unwrap()) && message.contains("max_bytes"),
            "error did not name the path and max_bytes: {message}"
        );
    }

    fn fixed_payload(len: usize) -> Vec<u8> {
        vec![0xab; len]
    }

    #[tokio::test]
    async fn byte_cap_evicts_oldest_rows_until_payload_bytes_fit() {
        let dir = tempfile::tempdir().unwrap();
        let mut spool = open_spool_with(&dir, 100, 500).await;

        for byte in 1..=2u8 {
            assert_eq!(
                spool
                    .commit(&NODE, &record(byte), &fixed_payload(200), 1, 1)
                    .await
                    .unwrap(),
                CommitOutcome::Stored { evicted: vec![] }
            );
        }
        assert_eq!(spool.len().await.unwrap(), 2);
        assert_eq!(spool.payload_bytes().await.unwrap(), 400);

        // A third 200-byte row exceeds max_bytes=500 by 100 bytes, so the
        // oldest row is evicted and the two newest fit exactly.
        assert_eq!(
            spool
                .commit(&NODE, &record(3), &fixed_payload(200), 3, 3)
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
        assert_eq!(spool.len().await.unwrap(), 2);
        assert_eq!(spool.payload_bytes().await.unwrap(), 400);
        assert_eq!(
            spool.next_pending().await.unwrap().unwrap().record_id,
            record(2)
        );
        assert!(!spool.delete(&NODE, &record(1)).await.unwrap());
    }

    #[tokio::test]
    async fn byte_cap_evicts_multiple_oldest_rows_until_fit() {
        let dir = tempfile::tempdir().unwrap();
        let mut spool = open_spool_with(&dir, 100, 250).await;

        for byte in 1..=3u8 {
            spool
                .commit(&NODE, &record(byte), &fixed_payload(50), 1, 1)
                .await
                .unwrap();
        }
        assert_eq!(spool.payload_bytes().await.unwrap(), 150);

        // 150 + 200 = 350 exceeds max_bytes=250; evicting the two oldest
        // 50-byte rows leaves 250 bytes.
        assert_eq!(
            spool
                .commit(&NODE, &record(4), &fixed_payload(200), 4, 4)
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
        assert_eq!(spool.len().await.unwrap(), 2);
        assert_eq!(spool.payload_bytes().await.unwrap(), 250);
        assert_eq!(
            spool.next_pending().await.unwrap().unwrap().record_id,
            record(3)
        );
    }

    #[tokio::test]
    async fn row_and_byte_caps_apply_together_in_one_transaction() {
        let dir = tempfile::tempdir().unwrap();
        let mut spool = open_spool_with(&dir, 2, 250).await;

        assert_eq!(
            spool
                .commit(&NODE, &record(1), &fixed_payload(100), 1, 1)
                .await
                .unwrap(),
            CommitOutcome::Stored { evicted: vec![] }
        );
        assert_eq!(
            spool
                .commit(&NODE, &record(2), &fixed_payload(150), 2, 2)
                .await
                .unwrap(),
            CommitOutcome::Stored { evicted: vec![] }
        );
        assert_eq!(spool.len().await.unwrap(), 2);
        assert_eq!(spool.payload_bytes().await.unwrap(), 250);

        // The new row breaks both caps: the row cap evicts row 1 first, then
        // the byte cap still sees 300 > 250 and evicts row 2.
        assert_eq!(
            spool
                .commit(&NODE, &record(3), &fixed_payload(150), 3, 3)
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
        assert_eq!(spool.len().await.unwrap(), 1);
        assert_eq!(spool.payload_bytes().await.unwrap(), 150);
        let row = spool.next_pending().await.unwrap().unwrap();
        assert_eq!(row.record_id, record(3));
        assert_eq!(row.payload, fixed_payload(150));
    }

    #[tokio::test]
    async fn duplicate_insert_evicts_nothing_at_the_byte_cap() {
        let dir = tempfile::tempdir().unwrap();
        let mut spool = open_spool_with(&dir, 10, 400).await;
        let original = fixed_payload(200);
        spool
            .commit(&NODE, &record(1), &original, 1, 1)
            .await
            .unwrap();
        spool
            .commit(&NODE, &record(2), &fixed_payload(200), 2, 2)
            .await
            .unwrap();
        assert_eq!(spool.payload_bytes().await.unwrap(), 400);

        // A duplicate at the exact byte cap evicts nothing and keeps the
        // original payload, even when the duplicate's payload is oversized.
        for duplicate in [fixed_payload(200), fixed_payload(1_000)] {
            assert_eq!(
                spool
                    .commit(&NODE, &record(1), &duplicate, 9, 9)
                    .await
                    .unwrap(),
                CommitOutcome::Duplicate
            );
            assert_eq!(spool.len().await.unwrap(), 2);
            assert_eq!(spool.payload_bytes().await.unwrap(), 400);
            let row = spool.next_pending().await.unwrap().unwrap();
            assert_eq!(row.record_id, record(1));
            assert_eq!(row.payload, original);
        }
    }

    #[tokio::test]
    async fn oversized_single_payload_is_rejected_without_insert() {
        let dir = tempfile::tempdir().unwrap();
        let mut spool = open_spool_with(&dir, 10, 300).await;

        // On an empty spool an oversized payload leaves nothing behind.
        assert_eq!(
            spool
                .commit(&NODE, &record(1), &fixed_payload(301), 1, 1)
                .await
                .unwrap(),
            CommitOutcome::Rejected {
                payload_bytes: 301,
                max_bytes: 300,
            }
        );
        assert_eq!(spool.len().await.unwrap(), 0);
        assert_eq!(spool.payload_bytes().await.unwrap(), 0);
        assert_eq!(spool.next_pending().await.unwrap(), None);

        // With existing rows, the rejected frame neither stores nor evicts.
        spool
            .commit(&NODE, &record(2), &fixed_payload(200), 2, 2)
            .await
            .unwrap();
        assert_eq!(
            spool
                .commit(&NODE, &record(3), &fixed_payload(301), 3, 3)
                .await
                .unwrap(),
            CommitOutcome::Rejected {
                payload_bytes: 301,
                max_bytes: 300,
            }
        );
        assert_eq!(spool.len().await.unwrap(), 1);
        assert_eq!(spool.payload_bytes().await.unwrap(), 200);
        assert_eq!(
            spool.next_pending().await.unwrap().unwrap().record_id,
            record(2)
        );
        assert!(!spool.delete(&NODE, &record(3)).await.unwrap());

        // A payload exactly equal to max_bytes is accepted and evicts the
        // older row so the cap holds.
        assert_eq!(
            spool
                .commit(&NODE, &record(4), &fixed_payload(300), 4, 4)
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
        assert_eq!(spool.len().await.unwrap(), 1);
        assert_eq!(spool.payload_bytes().await.unwrap(), 300);
        assert_eq!(
            spool.next_pending().await.unwrap().unwrap().record_id,
            record(4)
        );
    }

    #[tokio::test]
    async fn byte_cap_evictions_persist_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spool.db");
        {
            let mut spool = Spool::open(&path, 10, 300).await.unwrap();
            for byte in 1..=4u8 {
                spool
                    .commit(&NODE, &record(byte), &fixed_payload(100), byte as i64, 0)
                    .await
                    .unwrap();
            }
            assert_eq!(spool.len().await.unwrap(), 3);
            assert_eq!(spool.payload_bytes().await.unwrap(), 300);
        }

        let mut spool = Spool::open(&path, 10, 300).await.unwrap();
        assert_eq!(spool.schema_version().await.unwrap(), SCHEMA_VERSION);
        assert_eq!(spool.len().await.unwrap(), 3);
        assert_eq!(spool.payload_bytes().await.unwrap(), 300);
        assert_eq!(
            spool.next_pending().await.unwrap().unwrap().record_id,
            record(2)
        );
        assert_eq!(
            spool
                .commit(&NODE, &record(5), &fixed_payload(100), 5, 0)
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
        drop(spool);

        let spool = Spool::open(&path, 10, 300).await.unwrap();
        assert_eq!(spool.len().await.unwrap(), 3);
        assert_eq!(spool.payload_bytes().await.unwrap(), 300);
        assert_eq!(
            spool.next_pending().await.unwrap().unwrap().record_id,
            record(3)
        );
        let mut remaining = Vec::new();
        let mut spool = spool;
        while let Some(row) = spool.next_pending().await.unwrap() {
            remaining.push(row.record_id);
            assert!(spool.delete(&row.node_id, &row.record_id).await.unwrap());
        }
        assert_eq!(remaining, vec![record(3), record(4), record(5)]);
    }

    #[tokio::test]
    async fn compact_shrinks_file_after_deletes_with_pending_rows_intact() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spool.db");
        let mut spool = Spool::open(&path, 1_000, TEST_MAX_BYTES).await.unwrap();
        let row_id = |byte: u8, half: u8| {
            let mut id = record(byte);
            id[0] = half;
            id
        };
        for byte in 1..=250u8 {
            // 500 rows: two per record byte, distinguished by the first byte.
            for half in [0u8, 0x80] {
                spool
                    .commit(&NODE, &row_id(byte, half), &fixed_payload(200), 1, 1)
                    .await
                    .unwrap();
            }
        }
        assert_eq!(spool.len().await.unwrap(), 500);
        assert_eq!(spool.payload_bytes().await.unwrap(), 100_000);

        let before_deletes = std::fs::metadata(&path).unwrap().len();
        let mut kept = Vec::new();
        for byte in 1..=250u8 {
            for half in [0u8, 0x80] {
                let record_id = row_id(byte, half);
                if kept.len() < 5 {
                    kept.push(record_id);
                } else {
                    assert!(spool.delete(&NODE, &record_id).await.unwrap());
                }
            }
        }
        assert_eq!(spool.len().await.unwrap(), 5);
        assert_eq!(spool.payload_bytes().await.unwrap(), 1_000);
        let after_deletes = std::fs::metadata(&path).unwrap().len();
        assert!(
            after_deletes >= before_deletes,
            "deletes must not shrink the file before VACUUM: before={before_deletes} after_deletes={after_deletes}"
        );

        spool.compact().await.unwrap();
        let after = std::fs::metadata(&path).unwrap().len();
        assert!(
            after < after_deletes / 2,
            "compact must shrink the probe spool: before={after_deletes} after={after}"
        );
        assert!(
            after <= 20_480,
            "compact should shrink the 500-row probe spool to at most 20,480 bytes, got {after}"
        );
        let wal = PathBuf::from(format!("{}-wal", path.display()));
        if wal.exists() {
            assert_eq!(
                std::fs::metadata(&wal).unwrap().len(),
                0,
                "WAL sidecar should be empty after VACUUM"
            );
        }
        assert_eq!(spool.schema_version().await.unwrap(), SCHEMA_VERSION);
        assert_eq!(spool.len().await.unwrap(), 5);
        assert_eq!(spool.payload_bytes().await.unwrap(), 1_000);
        for expected in &kept {
            let row = spool.next_pending().await.unwrap().expect("kept row");
            assert_eq!(row.node_id, NODE);
            assert_eq!(row.record_id, *expected);
            assert_eq!(row.payload, fixed_payload(200));
            assert!(spool.delete(&NODE, expected).await.unwrap());
        }
        assert_eq!(spool.next_pending().await.unwrap(), None);
    }
}
