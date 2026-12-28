# Mobile gateway

Phone-side gateway for roadmap Phase 4 (`docs/architecture.md` M3, plan
`docs/m3-mobile-gateway.md`): a durable local store, a Zenoh subscriber that
spools node telemetry, and an uplink that sends oldest-first batches to the
fleet server and marks rows acked only after a matching v2 `Ack`.

## CLI (`src/main.rs`)

Same parsing style as `edge-gateway` and `fleet-server`: flags win over
environment variables, empty flag values and unknown flags are rejected, every
cap must be greater than zero, `--batch-max` is `1..=16`, and the positional
`host:port` must be a loopback address. Empty environment values are treated as
unset so the default applies.

| Flag | Environment | Default |
| --- | --- | --- |
| `--store <path>` / `--store=<path>` | `NIXY_MOBILE_STORE` | `nixy-mobile.db` |
| `--store-max-rows <n>` | `NIXY_MOBILE_STORE_MAX_ROWS` | `10000` (pending rows) |
| `--store-max-bytes <n>` | `NIXY_MOBILE_STORE_MAX_BYTES` | `16777216` (pending payload bytes) |
| `--history-max-rows <n>` | `NIXY_MOBILE_HISTORY_MAX_ROWS` | `2000` (acked history rows) |
| `--history-max-bytes <n>` | `NIXY_MOBILE_HISTORY_MAX_BYTES` | `4194304` (acked payload bytes) |
| `--batch-max <n>` | `NIXY_MOBILE_BATCH_MAX` | `1` (allowed `1..=16`) |
| `--ui-dir <path>` | `NIXY_MOBILE_UI_DIR` | `apps/mobile-ui/dist` |
| positional `host:port` | — | `127.0.0.1:8083` (loopback only) |

Startup logs:

- `Mobile gateway relaying node telemetry through store <path> (pending=<n>, history=<m>, batch_max=<k>)`
- `Mobile gateway HTTP API listening on <addr>`

The HTTP API and PWA static serving arrive in M3-6; this binary validates and
prints the loopback bind address.

## Ingest

The binary subscribes to `bench/nodes/telemetry` and decodes version-1
`Telemetry` frames into the local store:

- a new record is committed as a pending row and logged
  `Spooled node=<hex> record=<hex>`;
- a duplicate `(node_id, record_id)` keeps the original row, payload, value,
  and timestamps, evicts nothing, and is logged
  `Duplicate node=<hex> record=<hex> ignored`;
- invalid frames and non-telemetry messages are logged and dropped.

## Upload, ack-after-commit, and retry (`src/uplink.rs`)

The upload path selects up to `--batch-max` pending rows for the node of the
oldest pending row, oldest-first, concatenates their stored v1 frames in store
order, and sends one Zenoh query on `bench/gateway/telemetry` with a 2 s
timeout. The fleet server commits each reading before replying with a version-2
`Ack` carrying the record IDs it committed; a duplicate is still acknowledged.

- A row is marked acked (moved to local history) only after decoding a v2
  `Ack` whose `node` matches the batch node and whose `records` list contains
  that row's record ID. Partial acks mark the listed rows only.
- A timeout, error reply, malformed/wrong-node/missing ack leaves the selected
  rows pending.
- Failed attempts retry with backoff `500 ms -> 1 s -> 2 s -> 4 s -> 5 s`
  (capped at 5 s), logging `Uplink unavailable for node=<hex> record=<hex>;
  retrying in <n> ms (pending=<n>)` at most once per second. A matching ack
  resets the backoff.
- Every pending row is retried after a restart.
- `UplinkStatus` tracks the last successful server reply: the `uplink` state is
  `online` while that reply is under 5 s old and `offline` otherwise (starting
  `offline`). The HTTP `/api/status` endpoint added in M3-6 reads this state.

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

Tests: `cargo test --locked -p mobile-gateway`.
