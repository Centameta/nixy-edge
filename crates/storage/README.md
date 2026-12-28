# Storage

Durable fleet store on SQLite, owned by the fleet server. The crate owns the
`readings`, `faults`, and config schemas and their versioned SQL migrations in
`migrations/`, applied on open with `PRAGMA user_version`.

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
- `Storage::request_desired(node, base_revision, revision, interval_ms,
  now_ms)` runs one `BEGIN IMMEDIATE` transaction: it accepts the desired
  config only when `base_revision` (when `Some`) equals the current desired
  revision (0 when absent) **and** `revision` is greater than
  `max(current desired, current applied)`; the desired config is upserted and
  committed, and `DesiredResult::Accepted` is returned with the new desired
  row plus the applied snapshot. Otherwise it returns `DesiredResult::Rejected`
  with `RejectReason::BaseMismatch` or `RejectReason::RevisionNotNewer`, the
  current desired/applied snapshot, and no write.
- `Storage::record_applied(node, revision, interval_ms, now_ms)` upserts the
  applied config only when `revision` is newer than the stored applied
  revision (or no row exists); equal or older revisions are a no-op returning
  `false`.
- `Storage::desired_configs()`, `Storage::applied_configs()`,
  `Storage::desired_config(node)`, and `Storage::applied_config(node)` read
  the config tables, ordered by node id for startup loads.

`migrations/0001_readings.sql` creates the `readings` table (`id` insertion
order, 16-byte `node_id` and `record_id` blobs, `temperature_centi_c`,
`received_at_ms`, `UNIQUE (node_id, record_id)`) and the `readings_received_at`
index.

`migrations/0002_faults.sql` creates the `faults` table (`id` insertion order,
`fault_id` unique text, `kind`, 16-byte `node_id` and `record_id` blobs,
`detected_at_ms`, `detail`).

`migrations/0003_configs.sql` creates `desired_configs` and `applied_configs`
(node_id primary key, 16-byte blob check, positive `revision` and
`interval_ms`, request/applied timestamps) and advances
`PRAGMA user_version` to 3.

## Checks

```sh
cargo test --locked -p storage
cargo clippy --workspace --locked --all-targets -- -D warnings
cargo fmt --all --check
```
