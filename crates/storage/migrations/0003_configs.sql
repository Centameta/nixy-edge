-- crates/storage/migrations/0003_configs.sql
-- Applied in one transaction that also advances PRAGMA user_version to 3.
CREATE TABLE desired_configs (
    node_id         BLOB    PRIMARY KEY CHECK (length(node_id) = 16),
    revision        INTEGER NOT NULL CHECK (revision > 0),
    interval_ms     INTEGER NOT NULL CHECK (interval_ms > 0),
    requested_at_ms INTEGER NOT NULL
);

CREATE TABLE applied_configs (
    node_id        BLOB    PRIMARY KEY CHECK (length(node_id) = 16),
    revision       INTEGER NOT NULL CHECK (revision > 0),
    interval_ms    INTEGER NOT NULL CHECK (interval_ms > 0),
    applied_at_ms  INTEGER NOT NULL
);
