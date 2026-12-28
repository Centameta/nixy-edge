# Mobile gateway

Durable local store for the mobile gateway (roadmap Phase 4, `docs/architecture.md` M3):
one embedded Turso database holding the pending telemetry queue, the acked
local history, and the config-request/config-state tables at schema version 1.

## Store (`src/store.rs`)

- **Schema version 1** (`PRAGMA user_version = 1`):
  - `records` — pending rows plus acked history, keyed by 16-byte
    `node_id`/`record_id` blobs with `UNIQUE (node_id, record_id)`, holding
    the exact v1 frame `payload`, `temperature_centi_c`,
    `received_at_ms`, `committed_at_ms`, and nullable `acked_at_ms`.
  - `config_requests` — queued config requests (`node_id`, `base_revision`,
    `revision`, `interval_ms`, `state`, `detail`, `created_at_ms`,
    `updated_at_ms`).
  - `config_state` — latest known desired and applied revision/interval per
    node, plus `updated_at_ms`.
- **Commit:** `Store::commit` inserts payload, temperature, and timestamps in
  one transaction. `INSERT OR IGNORE` on `UNIQUE (node_id, record_id)` makes a
  duplicate keep the original row, payload, value, and timestamps and evict
  nothing.
- **Pending caps:** `StoreCaps::max_pending_rows` (default 10,000) and
  `max_pending_bytes` (default 16 MiB) evict the oldest pending rows by `seq`
  in the same transaction as the insert; each eviction is returned in
  `CommitOutcome::Stored { evicted }` and logged with the cap that caused it
  (`Evicted oldest pending node=<hex> record=<hex> (store max_rows=<n>|store
  max_bytes=<n>)`). A single payload larger than `max_pending_bytes` is
  deleted in the same transaction, logged, and returned as
  `CommitOutcome::Rejected`.
- **Ack:** `Store::ack` sets `acked_at_ms` on the matching pending row and
  keeps it as local history. Unknown or already-acked rows are no-ops (the
  first `acked_at_ms` wins).
- **History caps:** `max_history_rows` (default 2,000) and
  `max_history_bytes` (default 4 MiB) trim the oldest acked rows by
  `(acked_at_ms, seq)` after an ack and at startup, never touching pending
  rows, and log one `Trimmed local history rows=<k> bytes=<b>` line.
- **Compaction:** at startup, when the file length exceeds
  `4 * live_payload_bytes + 65536`, the store runs `VACUUM` and logs
  `Compacted store <path> from <before> to <after> bytes`.
- **Config requests:** `insert_config_request` stores a `pending` row;
  `update_config_request` moves it once to `accepted`, `rejected_stale`, or
  `invalid` with the server's detail (terminal states are immutable);
  `pending_config_requests` lists rows still to submit.
- **Config cache:** `record_desired_config` / `record_applied_config` update
  the cached revision/interval only when the incoming revision is greater
  than or equal to the cached one; `config_state` / `config_state_for` read
  the last known state for offline display.

## Binary stub (M3-4)

The binary prints a stub line; CLI parsing, Zenoh ingest/uplink, and the
loopback HTTP API arrive in M3-5 and M3-6 (see
`docs/m3-mobile-gateway.md` §4.3).

Tests: `cargo test --locked -p mobile-gateway`.
