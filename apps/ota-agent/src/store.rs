//! SQLite state store for the ota-agent (M4-5).
//!
//! Mirrors the `ota_state`/`ota_releases` schema introduced by storage crate
//! migration `0004_ota.sql` but keeps `ota-agent` self-contained: each agent
//! instance owns its `ota.db` (WAL, `synchronous = FULL`, 5 s busy timeout).
//! M4-6 Zenoh delivery state lives in `crates/storage` and is out of scope.

use std::fmt;

use rusqlite::{ToSql, types::Type};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Schema version of the `ota.db` file owned by this agent.
pub(crate) const OTA_DB_SCHEMA_VERSION: u32 = 1;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS ota_state (
    id            INTEGER PRIMARY KEY CHECK (id = 1),
    device_id     TEXT    NOT NULL,
    active_version   INTEGER,
    active_sha256    TEXT,
    previous_version INTEGER,
    previous_sha256  TEXT,
    failed_version   INTEGER,
    failed_sha256  TEXT,
    state          TEXT    NOT NULL CHECK (state IN ('idle','activating','active','rolled_back','failed')),
    detail         TEXT    NOT NULL,
    updated_at_ms  INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS ota_releases (
    version        INTEGER PRIMARY KEY,
    sha256         TEXT    NOT NULL CHECK (length(sha256) = 64),
    label          TEXT    NOT NULL,
    dir            TEXT    NOT NULL,
    state          TEXT    NOT NULL CHECK (state IN ('staged','active','previous','rolled_back','failed')),
    installed_at_ms INTEGER NOT NULL,
    updated_at_ms  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_ota_releases_state ON ota_releases(state);
";

/// A version + payload sha256 pair as stored in `ota_state`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReleaseVersion {
    pub version: u32,
    pub sha256: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum AgentState {
    Idle,
    Activating,
    Active,
    RolledBack,
    Failed,
}

impl AgentState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            AgentState::Idle => "idle",
            AgentState::Activating => "activating",
            AgentState::Active => "active",
            AgentState::RolledBack => "rolled_back",
            AgentState::Failed => "failed",
        }
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        match text {
            "idle" => Some(AgentState::Idle),
            "activating" => Some(AgentState::Activating),
            "active" => Some(AgentState::Active),
            "rolled_back" => Some(AgentState::RolledBack),
            "failed" => Some(AgentState::Failed),
            _ => None,
        }
    }
}

/// Stored row for a released version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReleaseRecord {
    pub version: u32,
    pub sha256: String,
    pub label: String,
    pub dir: String,
    pub state: String,
    pub installed_at_ms: i64,
    pub updated_at_ms: i64,
}

/// In-memory view of `ota_state`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StateRow {
    pub device_id: String,
    pub active: Option<ReleaseVersion>,
    pub previous: Option<ReleaseVersion>,
    pub failed: Option<ReleaseVersion>,
    pub state: AgentState,
    pub detail: String,
    pub updated_at_ms: i64,
}

#[derive(Debug)]
pub(crate) enum StoreError {
    Migration {
        supported: u32,
        found: u32,
    },
    Sqlite {
        path: std::path::PathBuf,
        source: rusqlite::Error,
    },
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::Migration { supported, found } => write!(
                f,
                "ota.db schema unsupported: supported {supported}, found {found}"
            ),
            StoreError::Sqlite { path, source } => {
                write!(f, "ota.db at {}: {source}", path.display())
            }
        }
    }
}

impl std::error::Error for StoreError {}

impl From<rusqlite::Error> for StoreError {
    fn from(source: rusqlite::Error) -> Self {
        StoreError::Sqlite {
            path: PathBuf::new(),
            source,
        }
    }
}

pub(crate) struct Store {
    conn: rusqlite::Connection,
    path: std::path::PathBuf,
}

impl fmt::Debug for Store {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Store").field("path", &self.path).finish()
    }
}

impl Store {
    /// Open (creating if needed) the state database at `path`, associate it
    /// with `device_id`, and perform startup reconciliation: a fresh database
    /// starts `idle`; a dirty database with an `activating` release is rolled
    /// back so `current` points at the previous release on next boot.
    pub(crate) fn open(
        path: impl AsRef<std::path::Path>,
        device_id: &str,
        now_ms: i64,
    ) -> Result<Self, StoreError> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|error| StoreError::Sqlite {
                path: path.clone(),
                source: rusqlite::Error::FromSqlConversionFailure(
                    0,
                    Type::Null,
                    format!("create_dir_all: {error}").into(),
                ),
            })?;
        }
        let conn = rusqlite::Connection::open(&path).map_err(|source| StoreError::Sqlite {
            path: path.clone(),
            source,
        })?;
        conn.pragma_update(None, "journal_mode", "WAL")
            .map_err(|source| StoreError::Sqlite {
                path: path.clone(),
                source,
            })?;
        conn.pragma_update(None, "synchronous", "FULL")
            .map_err(|source| StoreError::Sqlite {
                path: path.clone(),
                source,
            })?;
        conn.pragma_update(None, "busy_timeout", 5000)
            .map_err(|source| StoreError::Sqlite {
                path: path.clone(),
                source,
            })?;
        conn.execute_batch(SCHEMA)
            .map_err(|source| StoreError::Sqlite {
                path: path.clone(),
                source,
            })?;
        migrate(&conn)?;
        let mut this = Self { conn, path };
        this.initialize(device_id, now_ms)?;
        Ok(this)
    }

    fn initialize(&mut self, device_id: &str, now_ms: i64) -> Result<(), StoreError> {
        let row: Option<(u32,)> =
            match self
                .conn
                .query_row("SELECT id FROM ota_state WHERE id = 1", [], |row| {
                    row.get::<_, u32>(0)
                }) {
                Ok(version) => Some((version,)),
                Err(rusqlite::Error::QueryReturnedNoRows) => None,
                Err(error) => return Err(error.into()),
            };
        if row.is_none() {
            self.conn.execute(
                "INSERT INTO ota_state (id, device_id, active_version, active_sha256, previous_version, previous_sha256, failed_version, failed_sha256, state, detail, updated_at_ms)
                 VALUES (1, ?1, NULL, NULL, NULL, NULL, NULL, NULL, 'idle', '', ?2)",
                (&device_id, &now_ms),
            )?;
            return Ok(());
        }
        let state = self.state()?;
        if state.state == AgentState::Activating {
            // Dirty state from an interrupted update: roll back to the previous
            // release so `current` is consistent on next boot.
            let attempted = state.failed.as_ref().map(|r| r.version);
            self.record_rollback(attempted, state.detail.as_str(), now_ms)?;
        }
        Ok(())
    }

    /// Read the current `ota_state` row.
    pub(crate) fn state(&self) -> Result<StateRow, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT device_id, active_version, active_sha256, previous_version, previous_sha256,
                    failed_version, failed_sha256, state, detail, updated_at_ms
             FROM ota_state WHERE id = 1",
        )?;
        let row = stmt.query_row([], |row| {
            Ok(StateRow {
                device_id: row.get(0)?,
                active: optional_version_pair(row, 1, 2)?,
                previous: optional_version_pair(row, 3, 4)?,
                failed: optional_version_pair(row, 5, 6)?,
                state: AgentState::parse(&row.get::<_, String>(7)?).ok_or_else(|| {
                    rusqlite::Error::FromSqlConversionFailure(
                        7,
                        Type::Text,
                        "invalid state".to_string().into(),
                    )
                })?,
                detail: row.get(8)?,
                updated_at_ms: row.get(9)?,
            })
        })?;
        Ok(row)
    }

    /// All releases recorded in `ota_releases`, newest `updated_at_ms` first.
    pub(crate) fn releases(&self) -> Result<Vec<ReleaseRecord>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT version, sha256, label, dir, state, installed_at_ms, updated_at_ms
             FROM ota_releases ORDER BY updated_at_ms DESC, version DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(ReleaseRecord {
                version: row.get(0)?,
                sha256: row.get(1)?,
                label: row.get(2)?,
                dir: row.get(3)?,
                state: row.get(4)?,
                installed_at_ms: row.get(5)?,
                updated_at_ms: row.get(6)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// The release currently in `staged` state, if any (used for interrupted
    /// update recovery and the `/api/status` snapshot while activating).
    pub(crate) fn staged_release(&self) -> Result<Option<ReleaseVersion>, StoreError> {
        let row: Option<(u32, String)> = match self.conn.query_row(
            "SELECT version, sha256 FROM ota_releases WHERE state = 'staged' ORDER BY updated_at_ms DESC, version DESC LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ) {
            Ok(row) => Some(row),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(error) => return Err(error.into()),
        };
        Ok(row.map(|(version, sha256)| ReleaseVersion { version, sha256 }))
    }

    /// Record that `version`/`sha256` is already installed (idempotent
    /// re-delivery).
    pub(crate) fn mark_already_installed(&mut self, now_ms: i64) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE ota_state SET state = 'active', detail = 'already_installed', updated_at_ms = ?1 WHERE id = 1",
            [&now_ms as &dyn ToSql],
        )?;
        Ok(())
    }

    /// Begin an activation (§4.4.2 step 3): in one transaction mark
    /// `candidate` as `staged`, move the current `active` release to
    /// `previous`, clear any recorded `failed` release, and set
    /// `state = 'activating'`. While activating, `active_version` is NULL and
    /// `previous_version` holds the last confirmed release; `/api/status` and
    /// M4-6 heartbeats therefore report no active/installed version until the
    /// health check confirms the new release.
    pub(crate) fn begin_activating(
        &mut self,
        candidate: &ReleaseCandidate,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let state = self.state()?;
        let previous = state.active.clone();
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO ota_releases (version, sha256, label, dir, state, installed_at_ms, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, 'staged', ?5, ?5)
             ON CONFLICT(version) DO UPDATE SET
                 sha256 = excluded.sha256,
                 label = excluded.label,
                 dir = excluded.dir,
                 state = 'staged',
                 updated_at_ms = excluded.updated_at_ms",
            (
                &candidate.version,
                &candidate.sha256,
                &candidate.label,
                &candidate.dir,
                &now_ms,
            ),
        )?;
        if let Some(previous) = &previous {
            tx.execute(
                "INSERT INTO ota_releases (version, sha256, label, dir, state, installed_at_ms, updated_at_ms)
                 VALUES (?1, ?2, '', '', 'previous', ?3, ?3)
                 ON CONFLICT(version) DO UPDATE SET
                     state = 'previous',
                     updated_at_ms = excluded.updated_at_ms",
                (&previous.version, &previous.sha256, &now_ms),
            )?;
        }
        tx.execute(
            "UPDATE ota_state SET active_version = NULL, active_sha256 = NULL, previous_version = ?1, previous_sha256 = ?2,
                     failed_version = NULL, failed_sha256 = NULL,
                     state = 'activating', detail = '', updated_at_ms = ?3 WHERE id = 1",
            (
                previous.as_ref().map(|r| r.version as i64),
                previous.as_ref().map(|r| r.sha256.as_str()),
                &now_ms,
            ),
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Mark the staged release `active` (health check passed) in one
    /// transaction so a crash can never leave the release row `active` while
    /// `ota_state` is still `activating` (§4.4.2 step 6).
    pub(crate) fn confirm_active(
        &mut self,
        version: &ReleaseVersion,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE ota_releases SET state = 'active', updated_at_ms = ?1 WHERE version = ?2",
            (&now_ms, &version.version),
        )?;
        tx.execute(
            "UPDATE ota_state SET active_version = ?1, active_sha256 = ?2,
                     state = 'active', detail = 'activated', updated_at_ms = ?3 WHERE id = 1",
            (&version.version, &version.sha256, &now_ms),
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Mark the in-flight activation as rolled back: the attempted version
    /// becomes `failed`, the previous release becomes `active` again.
    pub(crate) fn rollback_failed(
        &mut self,
        version: &ReleaseVersion,
        reason: &str,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let detail = reason.to_string();
        let previous = self.state()?.previous.clone();
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO ota_releases (version, sha256, label, dir, state, installed_at_ms, updated_at_ms)
             VALUES (?1, ?2, '', '', 'rolled_back', ?3, ?3)
             ON CONFLICT(version) DO UPDATE SET
                 sha256 = excluded.sha256,
                 state = 'rolled_back',
                 updated_at_ms = excluded.updated_at_ms",
            (&version.version, &version.sha256, &now_ms),
        )?;
        if let Some(previous) = &previous {
            tx.execute(
                "UPDATE ota_releases SET state = 'active', updated_at_ms = ?1 WHERE version = ?2",
                (&now_ms, &previous.version),
            )?;
        }
        tx.execute(
            "UPDATE ota_state SET active_version = COALESCE(?1, active_version), active_sha256 = COALESCE(?2, active_sha256),
                     failed_version = ?3, failed_sha256 = ?4,
                     previous_version = NULL, previous_sha256 = NULL,
                     state = 'rolled_back', detail = ?5, updated_at_ms = ?6 WHERE id = 1",
            (
                previous.as_ref().map(|r| r.version as i64),
                previous.as_ref().map(|r| r.sha256.as_str()),
                version.version as i64,
                &version.sha256,
                &detail,
                &now_ms,
            ),
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Record a rejection (pre-activation, §4.4.2): leaves `active` untouched
    /// and sets `detail = "rejected:<reason>"`. `failed_version` is set only
    /// when `version` is newer than the current floor `max(active, previous,
    /// failed)`, so a rejected downgrade never lowers the floor and the same
    /// rejected version stays recorded instead of being retried in a loop.
    pub(crate) fn record_rejection(
        &mut self,
        version: u32,
        sha256: &str,
        reason: &str,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let floor: u32 = self.conn.query_row(
            "SELECT MAX(COALESCE(active_version, 0), COALESCE(previous_version, 0), COALESCE(failed_version, 0))
             FROM ota_state WHERE id = 1",
            [],
            |row| row.get(0),
        )?;
        let detail = format!("rejected:{reason}");
        let tx = self.conn.transaction()?;
        if version > floor {
            tx.execute(
                "UPDATE ota_state SET state = 'failed', detail = ?1, failed_version = ?2, failed_sha256 = ?3,
                         updated_at_ms = ?4 WHERE id = 1",
                (&detail, version as i64, &sha256, &now_ms),
            )?;
            tx.execute(
                "INSERT INTO ota_releases (version, sha256, label, dir, state, installed_at_ms, updated_at_ms)
                 VALUES (?1, ?2, '', '', 'failed', ?3, ?3)
                 ON CONFLICT(version) DO UPDATE SET
                     sha256 = excluded.sha256,
                     state = 'failed',
                     updated_at_ms = excluded.updated_at_ms",
                (&version, &sha256, &now_ms),
            )?;
        } else {
            tx.execute(
                "UPDATE ota_state SET state = 'failed', detail = ?1, updated_at_ms = ?2 WHERE id = 1",
                (&detail, &now_ms),
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    fn record_rollback(
        &mut self,
        attempted: Option<u32>,
        detail: &str,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        if let Some(version) = attempted {
            tx.execute(
                "INSERT INTO ota_releases (version, sha256, label, dir, state, installed_at_ms, updated_at_ms)
                 VALUES (?1, '', '', '', 'rolled_back', ?2, ?2)
                 ON CONFLICT(version) DO UPDATE SET
                     state = 'rolled_back',
                     updated_at_ms = excluded.updated_at_ms",
                (version as i64, &now_ms),
            )?;
        }
        // Promote the previous release back to active and clear previous.
        tx.execute(
            "UPDATE ota_releases SET state = 'active', updated_at_ms = ?1
             WHERE version = (SELECT previous_version FROM ota_state WHERE id = 1)
               AND (SELECT previous_version FROM ota_state WHERE id = 1) IS NOT NULL",
            [&now_ms],
        )?;
        tx.execute(
            "UPDATE ota_state SET active_version = previous_version, active_sha256 = previous_sha256,
                     previous_version = NULL, previous_sha256 = NULL,
                     state = 'rolled_back', detail = ?1, updated_at_ms = ?2 WHERE id = 1",
            (&detail.to_string(), &now_ms),
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn path(&self) -> &std::path::Path {
        &self.path
    }
}

fn migrate(conn: &rusqlite::Connection) -> Result<(), StoreError> {
    let user_version: u32 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if user_version == 0 {
        // Fresh database: initialize at the current schema version.
        // `PRAGMA` does not accept bind parameters; the version is a const.
        conn.execute_batch(&format!("PRAGMA user_version = {OTA_DB_SCHEMA_VERSION}"))
            .map_err(|source| StoreError::Sqlite {
                path: PathBuf::new(),
                source,
            })?;
        return Ok(());
    }
    if user_version != OTA_DB_SCHEMA_VERSION {
        return Err(StoreError::Migration {
            supported: OTA_DB_SCHEMA_VERSION,
            found: user_version,
        });
    }
    Ok(())
}

fn optional_version_pair(
    row: &rusqlite::Row<'_>,
    version_col: usize,
    sha_col: usize,
) -> rusqlite::Result<Option<ReleaseVersion>> {
    let version: Option<u32> = row.get(version_col)?;
    let sha: Option<String> = row.get(sha_col)?;
    match (version, sha) {
        (Some(version), Some(sha256)) => Ok(Some(ReleaseVersion { version, sha256 })),
        (None, None) => Ok(None),
        _ => Err(rusqlite::Error::FromSqlConversionFailure(
            version_col,
            Type::Text,
            "version/sha256 pair is inconsistent".to_string().into(),
        )),
    }
}

/// Parameters for beginning an activation.
#[derive(Debug, Clone)]
pub(crate) struct ReleaseCandidate {
    pub version: u32,
    pub sha256: String,
    pub label: String,
    pub dir: String,
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    fn temp_store(dir: &tempfile::TempDir) -> Store {
        Store::open(dir.path().join("ota.db"), "test-device", 1000).unwrap()
    }

    #[test]
    fn fresh_store_is_idle() {
        let dir = tempfile::tempdir().unwrap();
        let store = temp_store(&dir);
        let state = store.state().unwrap();
        assert_eq!(state.state, AgentState::Idle);
        assert_eq!(state.device_id, "test-device");
        assert_eq!(state.active, None);
        assert_eq!(state.previous, None);
        assert_eq!(state.failed, None);
        assert_eq!(state.detail, "");
    }

    #[test]
    fn initialize_pragmas_and_schema() {
        let dir = tempfile::tempdir().unwrap();
        let store = temp_store(&dir);
        let journal: String = store
            .conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(journal, "wal");
        let sync: u8 = store
            .conn
            .query_row("PRAGMA synchronous", [], |row| row.get(0))
            .unwrap();
        assert_eq!(sync, 2);
        let busy: u32 = store
            .conn
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .unwrap();
        assert_eq!(busy, 5000);
        let version: u32 = store
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, OTA_DB_SCHEMA_VERSION);
    }

    #[test]
    fn unsupported_schema_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ota.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute("PRAGMA user_version = 2", []).unwrap();
        }
        let error = Store::open(&path, "test-device", 1000).unwrap_err();
        assert!(matches!(error, StoreError::Migration { .. }));
    }

    #[test]
    fn activate_confirm_rollback_persists() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = temp_store(&dir);

        store
            .confirm_active(
                &ReleaseVersion {
                    version: 1,
                    sha256: "aa".repeat(32),
                },
                1001,
            )
            .unwrap();
        let state = store.state().unwrap();
        assert_eq!(state.state, AgentState::Active);
        assert_eq!(state.active.as_ref().unwrap().version, 1);

        store
            .begin_activating(
                &ReleaseCandidate {
                    version: 2,
                    sha256: "bb".repeat(32),
                    label: "2.0.0".into(),
                    dir: "releases/2".into(),
                },
                2000,
            )
            .unwrap();
        let state = store.state().unwrap();
        assert_eq!(state.state, AgentState::Activating);
        assert_eq!(state.active, None);
        assert_eq!(state.previous.as_ref().unwrap().version, 1);

        store
            .confirm_active(
                &ReleaseVersion {
                    version: 2,
                    sha256: "bb".repeat(32),
                },
                3000,
            )
            .unwrap();
        let state = store.state().unwrap();
        assert_eq!(state.state, AgentState::Active);
        assert_eq!(state.active.as_ref().unwrap().version, 2);
        assert_eq!(state.previous.as_ref().unwrap().version, 1); // old active kept as previous
        let releases = store.releases().unwrap();
        assert_eq!(releases[0].version, 2);
        assert_eq!(releases[0].state, "active");
        assert_eq!(releases[1].version, 1);
        assert_eq!(releases[1].state, "previous");

        store
            .rollback_failed(
                &ReleaseVersion {
                    version: 2,
                    sha256: "bb".repeat(32),
                },
                "health_check_failed",
                4000,
            )
            .unwrap();
        let state = store.state().unwrap();
        assert_eq!(state.state, AgentState::RolledBack);
        assert_eq!(state.active.as_ref().unwrap().version, 1); // previous promoted back to active
        assert_eq!(state.failed.as_ref().unwrap().version, 2);
        assert_eq!(state.previous, None);
    }

    #[test]
    fn reopening_store_rolls_back_interrupted_update() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut store = Store::open(dir.path().join("ota.db"), "dev", 1000).unwrap();
            store
                .confirm_active(
                    &ReleaseVersion {
                        version: 1,
                        sha256: "aa".repeat(32),
                    },
                    1001,
                )
                .unwrap();
            store
                .begin_activating(
                    &ReleaseCandidate {
                        version: 3,
                        sha256: "cc".repeat(32),
                        label: "3.0.0".into(),
                        dir: "releases/3".into(),
                    },
                    2000,
                )
                .unwrap();
        }
        let store = Store::open(dir.path().join("ota.db"), "dev", 3000).unwrap();
        let state = store.state().unwrap();
        assert_eq!(state.state, AgentState::RolledBack); // interrupted activating rolled back on reopen
        assert_eq!(state.active.as_ref().unwrap().version, 1); // previous promoted back
        assert_eq!(state.previous, None);
        assert_eq!(state.failed, None); // store layer promotes previous; install layer records failed version
    }

    #[test]
    fn rejection_sets_failed_when_newer_than_floor() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = temp_store(&dir);
        store
            .record_rejection(5, &"dd".repeat(32), "wrong_target", 2000)
            .unwrap();
        let state = store.state().unwrap();
        assert_eq!(state.state, AgentState::Failed);
        assert_eq!(state.active, None);
        assert_eq!(state.failed.as_ref().unwrap().version, 5);
        assert_eq!(state.detail, "rejected:wrong_target");
        let releases = store.releases().unwrap();
        assert_eq!(releases[0].version, 5);
        assert_eq!(releases[0].state, "failed");

        store
            .record_rejection(4, &"ee".repeat(32), "downgrade", 3000)
            .unwrap();
        let state = store.state().unwrap();
        assert_eq!(state.failed.as_ref().unwrap().version, 5); // downgrade does not lower the floor
        assert_eq!(state.detail, "rejected:downgrade");
    }

    #[test]
    fn rejection_floor_is_max_of_active_previous_and_failed() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = temp_store(&dir);
        let sha = |n: u8| format!("{n:0>64}");
        // active=1, previous=6, failed=4: the floor is 6, not the first
        // non-NULL column (active) and not the failed version.
        store
            .conn
            .execute(
                "UPDATE ota_state SET active_version = 1, active_sha256 = ?1,
                         previous_version = 6, previous_sha256 = ?1,
                         failed_version = 4, failed_sha256 = ?1 WHERE id = 1",
                [&sha(1)],
            )
            .unwrap();
        store
            .record_rejection(5, &sha(5), "downgrade", 2000)
            .unwrap();
        let state = store.state().unwrap();
        assert_eq!(state.state, AgentState::Failed);
        assert_eq!(state.failed.as_ref().unwrap().version, 4); // 5 < floor 6: floor unchanged
        assert_eq!(state.detail, "rejected:downgrade");
        assert_eq!(state.active.as_ref().unwrap().version, 1);

        store
            .record_rejection(7, &sha(7), "wrong_target", 3000)
            .unwrap();
        let state = store.state().unwrap();
        assert_eq!(state.failed.as_ref().unwrap().version, 7); // 7 > floor 6: new floor
        assert_eq!(state.detail, "rejected:wrong_target");
    }

    #[test]
    fn rejection_after_rollback_keeps_higher_failed_floor() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = temp_store(&dir);
        let sha = |n: u8| format!("{n:0>64}");
        store
            .confirm_active(
                &ReleaseVersion {
                    version: 1,
                    sha256: sha(1),
                },
                1000,
            )
            .unwrap();
        store
            .begin_activating(
                &ReleaseCandidate {
                    version: 4,
                    sha256: sha(4),
                    label: "4.0.0".into(),
                    dir: "releases/4".into(),
                },
                2000,
            )
            .unwrap();
        store
            .rollback_failed(
                &ReleaseVersion {
                    version: 4,
                    sha256: sha(4),
                },
                "health_check_failed",
                3000,
            )
            .unwrap();
        // active=1, failed=4: a rejected v3 is below the floor max(1, 4) = 4.
        store
            .record_rejection(3, &sha(3), "wrong_target", 4000)
            .unwrap();
        let state = store.state().unwrap();
        assert_eq!(state.active.as_ref().unwrap().version, 1);
        assert_eq!(state.failed.as_ref().unwrap().version, 4);
        assert_eq!(state.failed.as_ref().unwrap().sha256, sha(4));
        assert_eq!(state.detail, "rejected:wrong_target");
        assert!(
            !store
                .releases()
                .unwrap()
                .iter()
                .any(|release| release.version == 3)
        );
    }

    #[test]
    fn begin_activating_clears_failed_release() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = temp_store(&dir);
        let sha = |n: u8| format!("{n:0>64}");
        store
            .confirm_active(
                &ReleaseVersion {
                    version: 1,
                    sha256: sha(1),
                },
                1000,
            )
            .unwrap();
        store
            .begin_activating(
                &ReleaseCandidate {
                    version: 4,
                    sha256: sha(4),
                    label: "4.0.0".into(),
                    dir: "releases/4".into(),
                },
                2000,
            )
            .unwrap();
        store
            .rollback_failed(
                &ReleaseVersion {
                    version: 4,
                    sha256: sha(4),
                },
                "health_check_failed",
                3000,
            )
            .unwrap();
        assert_eq!(store.state().unwrap().failed.as_ref().unwrap().version, 4);

        // §4.4.2 step 3: starting the next activation clears failed_*.
        store
            .begin_activating(
                &ReleaseCandidate {
                    version: 5,
                    sha256: sha(5),
                    label: "5.0.0".into(),
                    dir: "releases/5".into(),
                },
                4000,
            )
            .unwrap();
        let state = store.state().unwrap();
        assert_eq!(state.state, AgentState::Activating);
        assert_eq!(state.failed, None);
        let (failed_version, failed_sha256): (Option<u32>, Option<String>) = store
            .conn
            .query_row(
                "SELECT failed_version, failed_sha256 FROM ota_state WHERE id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(failed_version, None);
        assert_eq!(failed_sha256, None);

        store
            .confirm_active(
                &ReleaseVersion {
                    version: 5,
                    sha256: sha(5),
                },
                5000,
            )
            .unwrap();
        let state = store.state().unwrap();
        assert_eq!(state.state, AgentState::Active);
        assert_eq!(state.active.as_ref().unwrap().version, 5);
        assert_eq!(state.failed, None);
    }

    #[test]
    fn confirm_active_is_one_transaction() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = temp_store(&dir);
        let sha = |n: u8| format!("{n:0>64}");
        store
            .confirm_active(
                &ReleaseVersion {
                    version: 1,
                    sha256: sha(1),
                },
                1000,
            )
            .unwrap();
        store
            .begin_activating(
                &ReleaseCandidate {
                    version: 2,
                    sha256: sha(2),
                    label: "2.0.0".into(),
                    dir: "releases/2".into(),
                },
                2000,
            )
            .unwrap();
        // Inject a failure on the second UPDATE of confirm_active: without a
        // transaction the release row would stay `active` while state remains
        // `activating`.
        store
            .conn
            .execute_batch(
                "CREATE TRIGGER fail_state_update BEFORE UPDATE ON ota_state
                 BEGIN SELECT RAISE(ABORT, 'injected'); END;",
            )
            .unwrap();
        let error = store
            .confirm_active(
                &ReleaseVersion {
                    version: 2,
                    sha256: sha(2),
                },
                3000,
            )
            .unwrap_err();
        assert!(matches!(error, StoreError::Sqlite { .. }));
        store
            .conn
            .execute_batch("DROP TRIGGER fail_state_update")
            .unwrap();

        let state = store.state().unwrap();
        assert_eq!(state.state, AgentState::Activating);
        assert_eq!(state.active, None);
        assert_eq!(state.previous.as_ref().unwrap().version, 1);
        let releases = store.releases().unwrap();
        let staged = releases
            .iter()
            .find(|release| release.version == 2)
            .unwrap();
        assert_eq!(staged.state, "staged");
        let active = releases
            .iter()
            .find(|release| release.version == 1)
            .unwrap();
        assert_eq!(active.state, "previous");
    }

    #[test]
    fn releases_listing_order() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = temp_store(&dir);
        store
            .record_rejection(1, &"11".repeat(32), "wrong_target", 1000)
            .unwrap();
        store
            .record_rejection(2, &"22".repeat(32), "wrong_target", 2000)
            .unwrap();
        let releases = store.releases().unwrap();
        assert_eq!(releases.len(), 2);
        assert_eq!(releases[0].version, 2);
        assert_eq!(releases[1].version, 1);
        assert_eq!(releases[0].state, "failed");
        assert_eq!(releases[1].state, "failed");
    }
}
