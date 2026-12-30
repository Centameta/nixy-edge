-- crates/storage/migrations/0005_advisories.sql
-- Applied in one transaction that also advances PRAGMA user_version to 5.
CREATE TABLE advisories (
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    advisory_id       TEXT    NOT NULL UNIQUE,
    model_id          TEXT    NOT NULL,
    model_version     INTEGER NOT NULL CHECK (model_version > 0),
    model_sha256      TEXT    NOT NULL CHECK (length(model_sha256) = 64),
    node_id           BLOB    NOT NULL CHECK (length(node_id) = 16),
    record_id         BLOB    NOT NULL CHECK (length(record_id) = 16),
    detected_at_ms    INTEGER NOT NULL,
    score_milli_sigma INTEGER NOT NULL CHECK (score_milli_sigma >= 0),
    confidence        TEXT    NOT NULL CHECK (confidence IN ('high','medium','low')),
    routing           TEXT    NOT NULL CHECK (routing IN ('advisory','needs_human_inspection')),
    detail            TEXT    NOT NULL
);

CREATE INDEX advisories_detected_at ON advisories (detected_at_ms);
