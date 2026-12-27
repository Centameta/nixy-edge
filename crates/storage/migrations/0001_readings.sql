CREATE TABLE readings (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    node_id             BLOB    NOT NULL CHECK (length(node_id) = 16),
    record_id           BLOB    NOT NULL CHECK (length(record_id) = 16),
    temperature_centi_c INTEGER NOT NULL,
    received_at_ms      INTEGER NOT NULL,
    UNIQUE (node_id, record_id)
);

CREATE INDEX readings_received_at ON readings (received_at_ms);
