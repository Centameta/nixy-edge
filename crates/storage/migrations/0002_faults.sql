CREATE TABLE faults (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    fault_id       TEXT    NOT NULL UNIQUE,
    kind           TEXT    NOT NULL,
    node_id        BLOB    NOT NULL CHECK (length(node_id) = 16),
    record_id      BLOB    NOT NULL CHECK (length(record_id) = 16),
    detected_at_ms INTEGER NOT NULL,
    detail         TEXT    NOT NULL
);
