# Mobile gateway

Phone-side gateway for roadmap Phase 4 (`docs/architecture.md` M3 and M4,
plans `docs/m3-mobile-gateway.md` and `docs/m4-signed-ota.md`): a durable
local store, a Zenoh subscriber that spools node telemetry, an uplink that
sends oldest-first batches to the fleet server and marks rows acked only
after a matching v2 `Ack`, a config request queue that reconciles pending
requests against the fleet server's compare-and-swap config queryable, and
the M4-9 OTA package cache, mobile-assisted delivery queue, and delivery task
that pushes a cached signed package to the Pi's `bench/device/ota` queryable
and reports the Pi's commit reply to the fleet server.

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
| `--ota-trusted-keys <path>` | `NIXY_MOBILE_OTA_TRUSTED_KEYS` | unset: OTA disabled |
| `--ota-max-bytes <n>` | `NIXY_MOBILE_OTA_MAX_BYTES` | `67108864` (total cached package bytes and upload body cap) |
| `--ota-chunk-size <n>` | `NIXY_MOBILE_OTA_CHUNK_SIZE` | `16384` (allowed `1..=65536`) |
| positional `host:port` | — | `127.0.0.1:8083` (loopback only) |

When `--ota-trusted-keys` is unset (and `NIXY_MOBILE_OTA_TRUSTED_KEYS` is
unset/empty), OTA is disabled: the OTA HTTP endpoints return
`503 {"schema":1,"error":"ota_disabled",...}`, `GET /api/ota` reports
`enabled:false` with empty arrays, and the delivery task does not run. When
the flag is set, the JSON trusted-key file (`1..=4` entries) is loaded at
startup and a missing or invalid file fails startup with a message naming the
path. `--ota-chunk-size` must be `1..=65536`; `--ota-max-bytes` must be
positive.

Startup logs:

- `Mobile gateway relaying node telemetry through store <path> (pending=<n>, history=<m>, batch_max=<k>)`
- `Mobile gateway HTTP API listening on <addr>`

## HTTP API and PWA static serving (`src/http.rs`)

The binary serves the loopback HTTP API on the parsed address (non-loopback
addresses are rejected before binding) and serves the built PWA from
`--ui-dir` through `ServeDir`. Startup fails immediately, naming the resolved
path, when `<ui-dir>/index.html` is missing.

All JSON API responses carry `Cache-Control: no-store` and the API `schema` is
`1`:

- `GET /api/status` →
  `{"schema":1,"uplink":"online"|"offline","pending":N,"uploaded":N,"history":N,"nodes":["<32 hex>",...],"last_ack_at_ms":null|int,"last_received_at_ms":null|int,"caps":{"store_max_rows":...,"store_max_bytes":...,"history_max_rows":...,"history_max_bytes":...}}`.
  `pending` counts rows with `acked_at_ms IS NULL`; `uploaded` counts acked
  rows retained as history; `history` is all retained rows; `nodes` are the
  distinct stored record nodes as sorted 32-hex strings; `uplink` is `online`
  while the last successful server reply is under 5 s old and `offline`
  otherwise (starting `offline`).
- `GET /api/readings` → JSON array of `Reading` (`node`, `record`,
  `temperature_centi_c`), the last 128 retained rows in ascending `seq` order,
  with `x-local-status: waiting|live|stale` (5 s since the last new local
  commit, same freshness rule as the fleet API).
- `GET /api/config` →
  `{"schema":1,"nodes":[{"node":[16 ints],"desired":{"revision":N,"interval_ms":M}|null,"applied":{"revision":N,"interval_ms":M}|null,"requests":[{"revision":N,"base_revision":B,"interval_ms":M,"state":"pending|accepted|rejected_stale|invalid","detail":"...","created_at_ms":...,"updated_at_ms":...}]}]}`.
  Nodes are the sorted union of store nodes, config cache nodes, and request
  nodes.
- `POST /api/config/request` → body
  `{"node":[16 ints],"interval_ms":u32,"revision":u32|null,"base_revision":u32|null}`.
  Validates node length 16, `interval_ms > 0`, optional `revision > 0`, and
  optional `base_revision >= 0` (400 otherwise). When omitted, `base_revision`
  defaults to the cached desired revision for the node (0 if none) and
  `revision` defaults to `max(base_revision, cached applied revision) + 1`
  (400 on u32 overflow). Stores a `pending` request row and returns `202` with
  the request row (`id`, `node`, `base_revision`, `revision`, `interval_ms`,
  `state`, `detail`, `created_at_ms`, `updated_at_ms`).
- `GET /api/ota` → `{"schema":1,"enabled":true|false,"packages":[{"sha256","kind","target","version","label","size","stored_at_ms"}],"deliveries":[{"id","device_id","sha256","version","state":"pending|installed|rolled_back|failed","detail","active_version":1|null,"created_at_ms","updated_at_ms","reported":true|false}]}`.
  When OTA is disabled, `enabled` is `false` and both arrays are empty.
- `POST /api/ota/packages` → raw `NIXYOTA1` package bytes
  (`application/octet-stream`, body capped by `DefaultBodyLimit::max(--ota-max-bytes)`).
  Verifies the signature, manifest schema/fields, and payload hashes with the
  trusted keys; stores the exact bytes in `ota_packages`. Returns `201` with
  the cached metadata (`schema`, `sha256`, `kind`, `target`, `version`,
  `label`, `size`, `stored_at_ms`), `200` for a duplicate sha256 (original row
  kept), `400 {"schema":1,"error":"invalid",...}` for an invalid package,
  `413 {"error":"too_large",...}` over the body cap,
  `413 {"error":"store_full",...}` when the cache cannot fit the package after
  evicting unreferenced rows, or `503 {"error":"ota_disabled",...}`.
- `POST /api/ota/deliver` → body `{"device_id":"pi-gateway-01","sha256":"<64 hex>"}`.
  Validates a non-empty device id (at most 64 chars, no whitespace/control
  characters) and lowercase 64-hex sha256, requires a cached `pi-os` package,
  and inserts a `pending` delivery row (or returns the existing row for the
  same `(device_id, sha256)`). A `failed` row is queued again. Returns `202` with
  the queued delivery row, `200` with an existing row that is left as it is, `400` for invalid fields or a non-`pi-os` package,
  `404` for an unknown package, or `503` when OTA is disabled.
- `DELETE /api/ota/deliveries/<id>` → `204` once a `pending` delivery is dropped,
  `409 {"error":"not_pending",...}` for a finished one, or `404`.
- `GET /` and static assets → `ServeDir` over `--ui-dir` (the PWA dist).

## Config cache subscriptions

The binary subscribes to `bench/nodes/config` (v1 `DesiredConfig`) and
`bench/nodes/config-applied` (v1 `AppliedConfig`) and updates `config_state`
through `record_desired_config` / `record_applied_config`. An incoming revision
updates the cache only when it is greater than or equal to the cached revision
for that node; older revisions are ignored and logged
`Ignoring stale <desired|applied> config ...`. Invalid frames and
non-config messages are logged and dropped. The cache survives restarts in the
store file, so `/api/config` can show the last known desired/applied state
while offline.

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
  `offline`). `GET /api/status` reads this state.

## Config request queue and reconciliation (`src/config.rs`)

Pending `config_requests` rows (queued by `POST /api/config/request`) are
submitted oldest-first on Zenoh `bench/gateway/config` with the JSON `schema: 1`
request envelope
`{"schema":1,"node":[16 ints],"base_revision":B,"revision":R,"interval_ms":M}`
and a 2 s query timeout. A newly queued request wakes the idle queue
immediately; pending rows stored before a restart are submitted on startup.

Replies are parsed as the JSON `schema: 1` envelope
`{"schema":1,"outcome":"accepted"|"conflict"|"invalid"|"error","desired":{"revision":N,"interval_ms":M}|null,"applied":{...}|null,"detail":"..."}`:

- `accepted`: the request becomes `accepted` with the server detail; the
  `desired`/`applied` reply snapshot refreshes `config_state` (a requested
  change is still not shown as applied until the node confirms it on
  `bench/nodes/config-applied`).
- `conflict`: the request becomes `rejected_stale` with the server detail and
  `config_state` is refreshed from the reply snapshot (current desired and
  applied); the phone never auto-increments the revision and never resubmits
  the request.
- `invalid`: the request becomes `invalid` with the server detail.
- `error`, a timeout, no reply, or a malformed/unsupported-schema reply leaves
  the request `pending` and retries with backoff `500 ms -> 1 s -> 2 s -> 4 s
  -> 5 s` (capped at 5 s).

Log lines:

- terminal outcomes:
  `Config request node=<32 hex> base=<b> revision=<r> outcome=accepted|conflict|invalid`
- failed attempts (rate-limited to at most once per second):
  `Config request pending node=<32 hex> base=<b> revision=<r>; retrying in <n> ms`

A parsed config reply also refreshes the shared uplink freshness state read by
`GET /api/status`, and a terminal outcome resets the retry backoff.

## OTA package cache and mobile-assisted delivery (`src/ota.rs`)

The phone is a courier that caches a signed package and delivers it to the
Pi's `ota-agent` over `bench/device/ota` when the Pi cannot reach the fleet
server. It never signs, re-signs, or bypasses Pi verification.

- **Package verification:** `POST /api/ota/packages` parses the `NIXYOTA1`
  container with `--ota-max-bytes` and verifies it against the trusted keys
  (`crates/ota`) before caching the exact bytes by SHA-256 of the full package.
  Invalid containers/signatures/manifests/payloads return `400`; packages over
  the cap return `413`.
- **Cache cap and eviction:** total cached package bytes are capped by
  `--ota-max-bytes`. When an insert would exceed the cap, the oldest packages
  by `stored_at_ms` that have no `pending` delivery are deleted in the same
  transaction, each logging `Evicted cached OTA package sha256=<hex> (ota
  max_bytes=<n>)`; if the package still does not fit, the transaction rolls
  back and the upload returns `413 store_full`. A duplicate sha256 keeps the
  original row and returns `200`.
- **Deliveries:** `POST /api/ota/deliver` inserts one `pending` row per
  `(device_id, sha256)`; repeated requests return the existing row, and queue it
  again when it is `failed`. Pending rows survive restarts.
- **Delivery task:** wakes on a new pending row and on startup, then processes
  pending rows oldest-first. A device that does not take its delivery holds up
  only its own rows; the others are served in the same pass:
  1. `begin` on `bench/device/ota` with the cached metadata. `have` marks the
     delivery `installed` with the reply's `active_version`/`active_sha256`;
     `rejected` marks it `failed` with `detail = reason`; `ready` proceeds to
     chunks; a timeout or malformed reply leaves it `pending`. So does a reason
     that says nothing about the package: `busy`, `io_error`, `state_error`, or
     `install_failed`, here and on `commit`.
  2. `chunk` queries for offsets `0..size` in `--ota-chunk-size` steps with
     base64 `data`, requiring `chunk_ok` with `received == offset + len`. A
     chunk error restarts the delivery from `begin`; timeouts leave it
     `pending`.
  3. `commit`. Only a reply with `installed`, `rolled_back`, `failed`, or
     `rejected` (mapped to `failed`) moves the row out of `pending`, except for
     the reasons above and for `no_begin`, `incomplete`, and `hash_mismatch`,
     which restart the delivery from `begin`; it records
     `detail`, `active_version`, and `active_sha256` from the reply. This is
     the **ack-after-commit** contract: a timeout or malformed reply leaves
     the delivery `pending`, so the phone never reports `installed` without the
     Pi's commit reply.
  4. **Fleet report:** terminal rows with `reported_at_ms IS NULL` send
     `op:"delivery_ack"` on `bench/gateway/ota` with the stored
     `active_version`/`active_sha256`. Only `{"outcome":"accepted"}` sets
     `reported_at_ms`; timeouts/errors keep the row unreported and retry.
     Unreported rows survive a phone restart and are re-reported on startup.

Retries use the M3 backoff `500 ms -> 1 s -> 2 s -> 4 s -> 5 s` capped. Log
lines:

- `OTA delivery device=<id> version=<v> outcome=installed|rolled_back|failed`
- `OTA delivery pending device=<id> version=<v>; retrying in <n> ms` (at most
  once per second)
- `OTA report pending device=<id> version=<v>` (at most once per second)
- `OTA report accepted device=<id> version=<v>`

## Store (`src/store.rs`)

- **Schema version 2** (`PRAGMA user_version = 2`): opening a v1 store creates
  the two OTA tables in place (`CREATE TABLE IF NOT EXISTS`) and preserves
  every v1 row and config cache entry. Files with `user_version > 2` are
  rejected at startup.
  - `records` — pending rows plus acked history, keyed by 16-byte
    `node_id`/`record_id` blobs with `UNIQUE (node_id, record_id)`, holding
    the exact v1 frame `payload`, `temperature_centi_c`,
    `received_at_ms`, `committed_at_ms`, and nullable `acked_at_ms`.
  - `config_requests` — queued config requests (`node_id`, `base_revision`,
    `revision`, `interval_ms`, `state`, `detail`, `created_at_ms`,
    `updated_at_ms`).
  - `config_state` — latest known desired and applied revision/interval per
    node, plus `updated_at_ms`.
  - `ota_packages` — cached verified packages keyed by 64-hex `sha256`
    (`kind`, `target`, `version`, `label`, `size`, raw `package` bytes,
    `stored_at_ms`).
  - `ota_deliveries` — `id`, `device_id`, `sha256`, `version`,
    `state` (`pending|installed|rolled_back|failed`), `detail`,
    `active_version`, `active_sha256`, `created_at_ms`, `updated_at_ms`,
    nullable `reported_at_ms`, and `UNIQUE (device_id, sha256)`.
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
- **API queries:** `recent_readings(limit)` returns the last `limit` stored
  readings (pending and acked) in ascending `seq` order, `record_nodes()`
  lists distinct record nodes sorted by bytes, and `record_stats()` returns
  the pending/uploaded/history counts plus the last received and acked
  timestamps for `GET /api/status`.

## Checks

```sh
cargo test --locked -p mobile-gateway
bash bench/check-mobile-gateway.sh
bash bench/check-mobile-dedupe.sh
bash bench/check-mobile-config.sh
bash bench/check-mobile-ota.sh
cargo fmt --all --check
```

The four bench checks need `apps/mobile-ui/dist` built first with
`(cd apps/mobile-ui && trunk build --locked)`.
