//! Durable gateway spool backed by embedded Turso.
//!
//! The spool stores every valid version-1 telemetry frame received from a node
//! until the fleet server acknowledges its durable commit. Rows are keyed by
//! the source-assigned `(node_id, record_id)` pair so replayed frames
//! deduplicate without a clock, and a row cap evicts the oldest rows by
//! insertion sequence.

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
        /// within `max_rows`, in eviction order.
        evicted: Vec<EvictedRow>,
    },
    /// A row with the same `(node_id, record_id)` already existed; the
    /// original row, payload, and timestamps were kept.
    Duplicate,
}

/// Identity of a row evicted by the row cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EvictedRow {
    /// Node that originated the evicted record.
    pub node_id: [u8; 16],
    /// Source-assigned record ID of the evicted record.
    pub record_id: [u8; 16],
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
}

impl Spool {
    /// Opens or creates the spool at `path` with a row cap of `max_rows`.
    ///
    /// The schema is created idempotently and `PRAGMA user_version` is set to
    /// [`SCHEMA_VERSION`]. A file whose `user_version` is greater than
    /// [`SCHEMA_VERSION`] is rejected. `max_rows` must be greater than zero.
    ///
    /// # Errors
    ///
    /// Returns [`SpoolError::InvalidMaxRows`] when `max_rows` is zero,
    /// [`SpoolError::MissingParent`] when the parent directory does not exist,
    /// [`SpoolError::NonUtf8Path`] when the path is not valid UTF-8,
    /// [`SpoolError::Open`] when Turso cannot open or create the file,
    /// [`SpoolError::UnsupportedSchema`] when `user_version` is newer than
    /// this binary supports, and [`SpoolError::Sqlite`] when configuring the
    /// schema fails.
    pub async fn open(path: impl AsRef<Path>, max_rows: usize) -> Result<Self, SpoolError> {
        let path = path.as_ref().to_path_buf();
        if max_rows == 0 {
            return Err(SpoolError::InvalidMaxRows { path, max_rows });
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
    /// [`CommitOutcome::Duplicate`] without evicting anything. When a new row
    /// would push the spool past `max_rows`, the oldest rows by `seq` are
    /// deleted in the same transaction and returned in eviction order.
    ///
    /// # Errors
    ///
    /// Returns [`SpoolError::Sqlite`] when the transaction fails or
    /// [`SpoolError::CorruptRow`] when the row count cannot be read.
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
        let count = count_rows(&tx, path).await?;
        let mut evicted = Vec::new();
        if count > max_rows {
            let to_evict = count - max_rows;
            let mut rows = tx
                .query(
                    "SELECT node_id, record_id FROM spool ORDER BY seq LIMIT ?1",
                    (to_evict,),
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
                });
            }
            tx.execute(
                "DELETE FROM spool WHERE seq IN (SELECT seq FROM spool ORDER BY seq LIMIT ?1)",
                (to_evict,),
            )
            .await
            .map_err(|source| sqlite_error(path, source))?;
        }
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
        let path = &self.path;
        Ok(Some(SpoolRow {
            node_id: blob_id(&row, 0, path, "node_id")?,
            record_id: blob_id(&row, 1, path, "record_id")?,
            payload: blob(&row, 2, path, "payload")?,
            received_at_ms: integer(&row, 3, path, "received_at_ms")?,
            committed_at_ms: integer(&row, 4, path, "committed_at_ms")?,
        }))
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

    async fn open_spool(dir: &tempfile::TempDir, max_rows: usize) -> Spool {
        Spool::open(dir.path().join("spool.db"), max_rows)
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
            let mut spool = Spool::open(&path, 10).await.unwrap();
            for byte in 1..=5u8 {
                spool
                    .commit(&NODE, &record(byte), &telemetry_payload(byte, 2000), 1, 1)
                    .await
                    .unwrap();
            }
        }

        let mut spool = Spool::open(&path, 2).await.unwrap();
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
            let mut spool = Spool::open(&path, 10).await.unwrap();
            spool
                .commit(&NODE, &record(1), &first, 10, 11)
                .await
                .unwrap();
            spool
                .commit(&NODE, &record(2), &second, 20, 21)
                .await
                .unwrap();
        }

        let spool = Spool::open(&path, 10).await.unwrap();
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
            let _spool = Spool::open(&path, 10).await.unwrap();
        }
        {
            let db = Builder::new_local(path.to_str().unwrap())
                .build()
                .await
                .unwrap();
            let conn = db.connect().unwrap();
            conn.execute("PRAGMA user_version = 2", ()).await.unwrap();
        }

        let error = Spool::open(&path, 10).await.unwrap_err();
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
        let error = Spool::open(&missing, 10).await.unwrap_err();
        assert!(
            error.to_string().contains(missing.to_str().unwrap()),
            "error did not name the path: {error}"
        );

        let zero = dir.path().join("spool.db");
        let error = Spool::open(&zero, 0).await.unwrap_err();
        assert!(
            error.to_string().contains(zero.to_str().unwrap()),
            "error did not name the path: {error}"
        );
    }
}
