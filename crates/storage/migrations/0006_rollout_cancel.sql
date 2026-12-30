-- crates/storage/migrations/0006_rollout_cancel.sql
-- Applied in one transaction that also advances PRAGMA user_version to 6.
-- Allows the rollout state 'cancelled'. SQLite cannot change a CHECK in place,
-- so both rollout tables are rebuilt; the child goes first because it refers
-- to the parent.
CREATE TABLE ota_rollouts_v6 (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    kind          TEXT    NOT NULL CHECK (kind IN ('pi-os','stm32-node')),
    target        TEXT    NOT NULL,
    version       INTEGER NOT NULL CHECK (version > 0),
    sha256        TEXT    NOT NULL REFERENCES ota_packages(sha256),
    state         TEXT    NOT NULL CHECK (state IN ('in_progress','paused','completed','cancelled')),
    canary_device TEXT    NOT NULL,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
INSERT INTO ota_rollouts_v6
    SELECT id, kind, target, version, sha256, state, canary_device, created_at_ms, updated_at_ms
    FROM ota_rollouts;

CREATE TABLE ota_rollout_devices_v6 (
    rollout_id    INTEGER NOT NULL REFERENCES ota_rollouts_v6(id),
    device_id     TEXT    NOT NULL,
    position      INTEGER NOT NULL CHECK (position >= 0),
    state         TEXT    NOT NULL CHECK (state IN ('pending','in_progress','active','rolled_back','failed')),
    detail        TEXT    NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (rollout_id, device_id)
);
INSERT INTO ota_rollout_devices_v6
    SELECT rollout_id, device_id, position, state, detail, updated_at_ms
    FROM ota_rollout_devices;

DROP TABLE ota_rollout_devices;
DROP TABLE ota_rollouts;
ALTER TABLE ota_rollouts_v6 RENAME TO ota_rollouts;
ALTER TABLE ota_rollout_devices_v6 RENAME TO ota_rollout_devices;
