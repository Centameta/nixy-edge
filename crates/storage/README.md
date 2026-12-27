# Storage

Durable fleet reading store on SQLite, owned by the fleet server. The crate
owns the `readings` schema and its versioned SQL migrations in `migrations/`,
applied on open with `PRAGMA user_version`.

## What it owns

- `Storage::open(path)` opens or creates the database file (parent directory
  must exist), sets `journal_mode=WAL`, `synchronous=FULL`, `busy_timeout=5000`,
  and `foreign_keys=ON`, and applies pending migrations from `migrations/`.
  Each migration runs in one transaction that also advances
  `PRAGMA user_version`; a file whose `user_version` is newer than this binary
  supports is rejected with a clear error.
- `Storage::ingest(reading, received_at_ms)` inserts one reading keyed by the
  source-assigned `(node_id, record_id)` pair with
  `ON CONFLICT(node_id, record_id) DO NOTHING`, returning `Inserted` or
  `Duplicate`. A replayed record never creates a second row.
- `Storage::recent(limit)` returns the most recent readings in ascending
  insertion order, matching the `/readings` order. `Storage::count()` and
  `Storage::schema_version()` expose the row count and applied schema version.

`migrations/0001_readings.sql` creates the `readings` table (`id` insertion
order, 16-byte `node_id` and `record_id` blobs, `temperature_centi_c`,
`received_at_ms`, `UNIQUE (node_id, record_id)`) and the `readings_received_at`
index.

## Checks

```sh
cargo test --locked -p storage
cargo clippy --workspace --locked --all-targets -- -D warnings
cargo fmt --all --check
```
