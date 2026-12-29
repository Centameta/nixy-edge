-- crates/storage/migrations/0004_ota.sql
-- Applied in one transaction that also advances PRAGMA user_version to 4.
CREATE TABLE ota_packages (
    sha256         TEXT    PRIMARY KEY CHECK (length(sha256) = 64),
    kind           TEXT    NOT NULL CHECK (kind IN ('pi-os','stm32-node')),
    target         TEXT    NOT NULL,
    version        INTEGER NOT NULL CHECK (version > 0),
    label          TEXT    NOT NULL,
    size           INTEGER NOT NULL CHECK (size > 0),
    manifest_json  TEXT    NOT NULL,
    package        BLOB    NOT NULL,
    uploaded_at_ms INTEGER NOT NULL
);

CREATE TABLE ota_devices (
    device_id            TEXT    PRIMARY KEY,
    kind                 TEXT    NOT NULL CHECK (kind IN ('pi-os','stm32-node')),
    target               TEXT    NOT NULL,
    installed_version    INTEGER NOT NULL CHECK (installed_version >= 0),
    installed_sha256     TEXT,
    state                TEXT    NOT NULL CHECK (state IN ('idle','activating','active','rolled_back','failed')),
    detail               TEXT    NOT NULL,
    last_heartbeat_at_ms INTEGER NOT NULL,
    heartbeat_stale      INTEGER NOT NULL CHECK (heartbeat_stale IN (0,1)),
    updated_at_ms        INTEGER NOT NULL
);

CREATE TABLE ota_rollouts (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    kind          TEXT    NOT NULL CHECK (kind IN ('pi-os','stm32-node')),
    target        TEXT    NOT NULL,
    version       INTEGER NOT NULL CHECK (version > 0),
    sha256        TEXT    NOT NULL REFERENCES ota_packages(sha256),
    state         TEXT    NOT NULL CHECK (state IN ('in_progress','paused','completed')),
    canary_device TEXT    NOT NULL,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE ota_rollout_devices (
    rollout_id    INTEGER NOT NULL REFERENCES ota_rollouts(id),
    device_id     TEXT    NOT NULL,
    position      INTEGER NOT NULL CHECK (position >= 0),
    state         TEXT    NOT NULL CHECK (state IN ('pending','in_progress','active','rolled_back','failed')),
    detail        TEXT    NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (rollout_id, device_id)
);
