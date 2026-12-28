//! Durable fleet reading and fault store backed by bundled SQLite.
//!
//! The crate owns the fleet server's `readings` and `faults` tables and their versioned SQL
//! migrations under `migrations/`. [`Storage::open`] applies pending migrations
//! with `PRAGMA user_version`, and [`Storage::ingest`] inserts idempotently on
//! the source-assigned `(node_id, record_id)` key so gateway replays never
//! create duplicate rows.

use std::error::Error;
use std::fmt;
use std::path::{Path, PathBuf};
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

/// Error returned by [`Storage`] operations.
///
/// Every variant's [`fmt::Display`] output names the database path.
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
        }
    }
}

impl Error for StorageError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Open { source, .. }
            | Self::Migration { source, .. }
            | Self::Sqlite { source, .. } => Some(source),
            Self::MissingParent { .. } | Self::UnsupportedSchema { .. } => None,
        }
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
        let mut storage = Self { conn, path };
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
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Sqlite`] when the insert fails.
    pub fn ingest(
        &mut self,
        reading: Reading,
        received_at_ms: i64,
    ) -> Result<IngestOutcome, StorageError> {
        let changed = self
            .conn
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
            .map_err(|source| self.sqlite_error(source))?;
        Ok(if changed == 0 {
            IngestOutcome::Duplicate
        } else {
            IngestOutcome::Inserted
        })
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
        assert_eq!(storage.schema_version().expect("schema version"), 3);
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
            assert_eq!(storage.schema_version().expect("schema version"), 3);
        }

        let mut reopened = Storage::open(&path).expect("reopen store");
        assert_eq!(reopened.schema_version().expect("schema version"), 3);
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
            conn.pragma_update(None, "user_version", 4u32)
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
                assert_eq!(*found, 4);
                assert_eq!(*supported, 3);
            }
            other => panic!("expected UnsupportedSchema, got {other:?}"),
        }
        let message = error.to_string();
        assert!(
            message.contains(&path.display().to_string()),
            "message names path: {message}"
        );
        assert!(
            message.contains("schema version 4"),
            "message names found version: {message}"
        );
        assert!(
            message.contains("supported version 3"),
            "message names supported version: {message}"
        );

        let conn = Connection::open(&path).expect("reopen raw database");
        let version: u32 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("read version");
        assert_eq!(version, 4, "failed open must not change user_version");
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
        assert_eq!(storage.schema_version().expect("schema version"), 3);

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
        assert_eq!(reopened.schema_version().expect("schema version"), 3);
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
    fn config_tables_exist_at_schema_version_3_with_checks() {
        let dir = TempDir::new().expect("create temp dir");
        let storage = Storage::open(store_path(&dir)).expect("open fresh store");
        assert_eq!(storage.schema_version().expect("schema version"), 3);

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
}
