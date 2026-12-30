# Fleet server

Receives forwarded Zenoh telemetry, acknowledges durable commits, serves
native-to-native config control on `bench/gateway/config`, serves the signed
OTA package/rollout API and `bench/gateway/ota` queryable, optionally scores
committed readings with a signed advisory model, and serves recent readings,
reporting configuration, OTA status, and advisory alerts over a loopback HTTP
API.

## Ingest and acknowledgment

- The server declares a Zenoh queryable on `bench/gateway/telemetry`; it is
  the only telemetry ingest path. One query payload carries 1 to 16 version-1
  `Telemetry` frames concatenated in order for a single node; each frame is
  self-delimiting (version byte plus Postcard value) and split off with
  `wire_protocol::decode_prefix`. An empty payload, more than 16 frames,
  trailing garbage, a non-`Telemetry` frame, or frames that name different
  nodes is answered with `reply_err` and never stored.
- The server commits each reading in order through `crates/storage` (or the
  in-memory window when no database is configured), logging one
  `Committed node=<32 hex> record=<32 hex> outcome=<new|duplicate>` line per
  record, and replies with a single version-2 `Ack` on the same key carrying
  every record ID in query order only after all commits succeed. A storage
  failure replies `reply_err` and acknowledges none of the batch; records
  already committed stay durable and a retry reports them as duplicates. A
  duplicate `(node, record)` is still acknowledged because the row is already
  durable.
- The gateway (`apps/edge-gateway`) keeps each record in its Turso spool until
  it decodes that ack, and deletes the spool row only after the ack. A timeout,
  error reply, or non-matching ack leaves the row pending for retry, and the
  server's `(node, record)` key deduplicates the replay.

- A query may carry an attachment with one big-endian `i64` per frame: the
  Unix milliseconds at which the gateway received it. Without one that matches
  the batch, fault detection uses the arrival time at the server.

## Fault detection

`--device <device.yaml>` watches that device's node for faults. A reading is
compared with the one before it, using the reporting interval that the node
last confirmed, or else the one in the description:

| Kind | Rule |
| --- | --- |
| `dropped` | Sequence numbers are missing. One fault covers a run of missing readings. |
| `delayed` | A reading follows the previous one after more than 1.95 intervals. |
| `out_of_range` | The value is outside `sensor.valid_range`. |
| `silent` | Nothing arrives for more than 3 intervals. It replaces `dropped` and `delayed` for the same gap. |

`GET /faults` serves the latest 128 faults as JSON, oldest first, each with
`fault_id`, `kind`, `node`, `record`, `detected_at_ms` and `detail`. The
[fault ID](../../docs/sim-slice.md#fault-scenarios) is unique, so a retried or
replayed reading never adds a second record. With `--db`, faults are stored
next to the readings.

A node that sends nothing in the first 60 s after the server started looking
for it is reported as `silent` once, with sequence number 0.

Limits: an uplink outage longer
than 3 intervals also counts as silence, because the server cannot tell the
two apart. With `--db`, the interval that the node confirmed is kept across a
server restart. When a node restarts, it is judged by the description's
interval until it confirms its settings again.

## Who may use the HTTP API

The API listens on a loopback address and has no login. It answers `403` to a
request for any host name but `localhost` or a loopback address, and to a change
that comes from another site's web page, so a page the user has open cannot
reach it ([`local-web`](../../crates/local-web/README.md)). The mobile gateway
and the update agent have the same check.

## Reporting configuration

Desired configuration is what the cloud (or an accepted phone request) asked
a node to apply; applied configuration is only what the node confirmed with an
`AppliedConfig` v1 message on `bench/nodes/config-applied`. Desired and applied
state is stored in SQLite with `--db` and loaded at startup; without `--db`
the same state is kept in memory with the same rules.

- `GET /config` returns the node-confirmed applied configs as a JSON list,
  ordered by node ID, each
  `{"node":[16 bytes],"revision":n,"interval_ms":m}` (the existing shape).
  `GET /config/desired` returns the desired configs in the same shape. Both
  send `Cache-Control: no-store`.
- A node keeps its settings in memory only. When the boot prefix in its record
  IDs shows that it restarted, `GET /config` leaves it out until it confirms
  its settings again. The server publishes the newest settings again when a
  node restarted, when it never confirmed them, and up to three times for a
  node that was already running when the server started. The first repeat waits
  5 s after the request, each later wait doubles up to 5 minutes, and a node
  that sends nothing gets none. Each repeat logs
  `Sent desired config again node=<32 hex> revision=<n> interval_ms=<m>`.
- `POST /config` takes the same JSON object and rejects with `400` a zero
  `revision`, an `interval_ms` outside 10 to 86400000 (one day), and a
  `revision` more than 1000000 above the current one, because a node refuses
  every later revision that is not higher. It is monotonic and durable: a post is accepted
  only when `revision` is greater than both the stored desired and applied
  revisions. An accepted post persists the desired config, publishes a v1
  `DesiredConfig` on `bench/nodes/config`, and returns the submitted payload.
  A stale post returns `200` with the current desired config (or the current
  applied config when no desired config exists), logs
  `Ignored stale desired config node=<32 hex> revision=<n> current=<m>`, and
  publishes nothing.
- `AppliedConfig` messages on `bench/nodes/config-applied` are persisted only
  when their revision is newer than the stored applied revision (equal or
  older is a duplicate no-op), logging
  `Applied config node=<32 hex> revision=<n> interval_ms=<m> outcome=<new|duplicate>`
  and updating the node's fault watch as before.
- `bench/gateway/config` is a Zenoh queryable for native-to-native config
  control using a JSON envelope (`schema: 1`, outside `wire-protocol`).
  Request: `{"schema":1,"node":[16 bytes],"base_revision":n,"revision":n,"interval_ms":n}`.
  Reply:
  `{"schema":1,"outcome":"accepted"|"conflict"|"invalid"|"error","desired":{"revision":n,"interval_ms":m}|null,"applied":{...}|null,"detail":"..."}`.
  - `accepted`: `base_revision` equalled the current desired revision (0
    when none) and `revision` was greater than both the current desired and
    applied revisions. The desired config is committed through storage and
    the v1 `DesiredConfig` is published on `bench/nodes/config` before the
    reply is sent; `desired` is the committed config and `applied` the
    node-confirmed snapshot.
  - `conflict`: `base_revision` did not match the current desired revision or
    `revision` was not newer than the current desired/applied revisions.
    Nothing is stored or published; the reply carries the current
    desired/applied snapshots.
  - `invalid`: unparseable JSON, an unsupported `schema`, a `node` that is
    not 16 bytes, or a `revision` or `interval_ms` outside the limits of
    `POST /config`. `desired` and `applied`
    are null.
  - `error`: storage or publish failure; `desired` and `applied` carry the
    last known snapshot and the phone leaves the request pending and retries.
  - Queries take the same lock as `POST /config` and `AppliedConfig` ingest,
    so concurrent requests serialize and desired never moves backwards.
  - Logs: `Config request accepted node=<32 hex> base=<b> revision=<r> interval_ms=<m>`;
    `Config request conflict node=<32 hex> base=<b> revision=<r> reason=<base_mismatch|revision_not_newer> current_desired=<r|none> current_applied=<r|none>`;
    `Config request invalid [node=... base=... revision=... interval_ms=...] detail=<detail>`;
    `Config request error node=<32 hex> base=<b> revision=<r> interval_ms=<m> detail=<detail>`.

## Signed OTA

OTA is enabled only when both `--db` and `--ota-trusted-keys <path>` are set.
`--ota-trusted-keys` is a JSON array of 1..=4
`{"key_id":n,"public_key":"<64 hex>"}` entries (the `crates/ota` trust store).
Without either flag, `POST /ota/packages` and `POST /ota/rollouts` return
`503 {"schema":1,"error":"ota_disabled","detail":"..."}`, `GET /ota/status`
returns `enabled:false` with empty arrays, and the `bench/gateway/ota`
queryable is not declared.

All OTA HTTP responses send `Cache-Control: no-store`:

- `POST /ota/packages` — raw `NIXYOTA1` bytes (`application/octet-stream`,
  `DefaultBodyLimit::max(--ota-max-package-bytes)`). Parses and verifies the
  package with the trusted keys, then stores it by the SHA-256 of the package
  bytes. `201` with
  `{"schema":1,"sha256","kind","target","version","label","size"}`, `200`
  with the same body for a duplicate sha256,
  `400 {"schema":1,"error":"invalid","detail":"..."}`, or
  `413 {"schema":1,"error":"too_large","detail":"..."}`.
- `POST /ota/rollouts` — body
  `{"schema":1,"kind":"pi-os","target":"pi-gateway","version":2,"sha256":"<64 hex>","devices":["pi-gateway-01","pi-gateway-02"]}`.
  `devices` is 1..=32 unique non-empty ids; the first is the canary.
  `201` with the rollout JSON, `200` with the existing rollout for an
  identical `in_progress`/`paused` rollout, `400` invalid or package
  mismatch, `404` unknown package, `409` a listed device already has an
  `in_progress` rollout.
- `POST /ota/rollouts/<id>/resume` — continues a `paused` rollout. Devices that
  are not updated yet become `pending` again and are offered the package once
  more. A device that rolled this package back refuses it, which pauses the
  rollout again: it needs a package with a higher version. `409` with
  `wrong_state` when the rollout is not paused, `device_offline` when a device
  that is not updated yet sends no heartbeats, or `device_busy` when another
  rollout has taken a device.
- `POST /ota/rollouts/<id>/cancel` — ends an `in_progress` or `paused` rollout.
  Nothing more is offered; a device that already has the package may still
  install it. Both return `200` with the rollout, or `404` for an unknown id.
- `GET /ota/status` —
  `{"schema":1,"enabled":true,"packages":[...],"devices":[...],"rollouts":[...]}`.
  Packages carry `sha256`, `kind`, `target`, `version`, `label`, and `size`;
  devices carry `installed_version`, `installed_sha256`, `state`, `detail`,
  `last_heartbeat_at_ms`, and `heartbeat:"online"|"stale"` computed from
  `--heartbeat-timeout-ms`; rollouts carry
  `state:"in_progress"|"paused"|"completed"|"cancelled"`, `canary`, timestamps, and per-device rows in list order.

`bench/gateway/ota` is a Zenoh queryable (declared only when OTA is enabled)
using JSON `schema: 1` envelopes and the same `Storage` mutex as the HTTP
routes:

- `op:"heartbeat"` — device id, kind, target, installed version/sha256, state,
  detail, and optionally `attempt_sha256`, the package a `failed`,
  `rolled_back`, or `activating` state is about. Commits the heartbeat before replying with
  `{"schema":1,"outcome":"accepted","heartbeat":"online","update":null|{...}}`;
  `update` is non-null only when a rollout is eligible (canary first, or the
  canary row is `active`) and includes `sha256`, `kind`, `target`, `version`,
  `label`, `size`, and `chunk_size`.
- `op:"chunk"` — `{"schema":1,"op":"chunk","sha256":"<64 hex>","offset":n}`;
  replies
  `{"schema":1,"outcome":"chunk","sha256","offset","total_size","data":"<base64>"}`
  with the raw bytes `[offset, min(offset + chunk_size, total_size))`, or
  `invalid`/`not_found`/`error`.
- `op:"delivery_ack"` — reports an `installed`/`rolled_back`/`failed`
  delivery committed by the Pi; replies `{"schema":1,"outcome":"accepted"}`
  after the device and rollout state are committed.

The background sweep task runs every `--heartbeat-sweep-ms`, marks silent
devices stale, pauses `in_progress` rollouts that include a stale device
(`detail = heartbeat_stale`), and logs transitions only. Rollout rules: the
first listed device is the canary and non-canary devices are offered the
package only after the canary reports `active` at the rollout version; a
device that polls again without having installed the package is offered it again;
any `rolled_back`/`failed` report about the rollout's package or stale heartbeat
pauses the rollout; a
rollout completes when every listed device reports `active` at the rollout
version. Only `in_progress` rollouts block a new rollout for their devices.

Logs:

- `OTA package stored sha256=<hex> kind=<k> target=<t> version=<v> label=<l> size=<n>`
- `OTA package duplicate sha256=<hex>`
- `OTA rollout created id=<id> version=<v> sha256=<hex> devices=<n> canary=<id>`
- `OTA rollout paused id=<id> device=<id> reason=<rolled_back|failed|heartbeat_stale>`
- `OTA rollout completed id=<id> version=<v>`
- `OTA rollout resumed id=<id>` and `OTA rollout cancelled id=<id>`
- `OTA heartbeat device=<id> version=<v> state=<state>`
- `OTA heartbeat stale device=<id> age_ms=<n>`
- `OTA heartbeat recovered device=<id>`
- `OTA delivery ack device=<id> version=<v> outcome=<installed|rolled_back|failed>`
- `OTA update offered device=<id> version=<v> sha256=<hex>`

## Advisory inference

Advisory inference is disabled unless `--advisory-model-package <path>` names a
signed `NIXYOTA1` `model` package. When it is set, `--ota-trusted-keys` is
required and startup verifies the package with the same trust store as OTA:

- `Package::parse_with_limit` → `verify_for(PackageKind::Model, "fleet-server")`
  → `model_files()`, then `model.json`/`model-eval.json` are parsed with
  `crates/inference`. The evaluation report must have `passed: true` and match
  the model `model_id`, `model_version`, and exact `model.json` SHA-256; the
  signed manifest must agree on `model_id`, `version`, `algorithm`, and
  `target`.
- On success the server logs
  `Advisory model loaded id=<id> version=<v> sha256=<hex> algorithm=<alg> target=fleet-server`.
  A tampered, wrong-target, unknown-key, or failing-eval package, or missing
  trusted keys, logs `Advisory model rejected detail=<reason>` and exits
  non-zero before the HTTP API or Zenoh queryables start.
- `--advisory-canary-node <32 hex>` requires `--advisory-model-package`. It
  logs `Advisory canary scope node=<32 hex>` and only readings from that node
  are scored and emitted; other nodes are stored and acknowledged but not
  scored until the server is restarted without the flag.

Ingest order is unchanged: the reading is committed first (through
`Storage::ingest_capped` with `--db`, or the in-memory window otherwise), and
only an `Inserted` reading is scored. Duplicate/replayed readings are
acknowledged as before and produce no advisory. Each node has its own
`EwmaState` inside the inference `Engine`, guarded by a state lock. An emitted
advisory logs

`Advisory alert advisory_id=<id> node=<32 hex> record=<32 hex> confidence=<high|medium|low> routing=<advisory|needs_human_inspection> score_milli_sigma=<n>`

and is recorded through `Storage::record_advisory_capped` with `--db` (or the
bounded 128-entry in-memory window without `--db`). Advisory recording is
best-effort derived output: a failure logs
`Advisory storage failed advisory_id=<id> detail=<error>` and the reading is
still acknowledged. Advisories are never written to the `faults` table, and
`GET /faults` and the deterministic fault rules are unchanged.

`GET /advisories` sends `Cache-Control: no-store` and returns schema 1:

- disabled: `{"schema":1,"enabled":false,"model":null,"scope":null,"advisories":[]}`
- enabled:
  `{"schema":1,"enabled":true,"model":{"model_id":...,"model_version":n,"model_sha256":"<64 hex>","algorithm":"ewma_control"},"scope":{"kind":"all","node":null},"advisories":[...]}`
  (with `--advisory-canary-node`, `scope` is
  `{"kind":"canary","node":[16 bytes]}`)
- each advisory carries `advisory_id`, `model_id`, `model_version`,
  `model_sha256`, `node`, `record`, `detected_at_ms`, `score_milli_sigma`,
  `confidence`, `routing`, and `detail`. The endpoint returns the latest 128
  advisories, oldest first (the same bound as `/faults`); the SQLite table
  retains up to `--advisories-max-rows`.

With `--db`, the `readings` and `advisories` tables are capped at
`--readings-max-rows` and `--advisories-max-rows`. Each new insert evicts the
oldest rows beyond the cap in the same transaction and logs
`Evicted readings count=<n> (readings max_rows=<m>)` or
`Evicted advisories count=<n> (advisories max_rows=<m>)`; duplicate inserts
evict nothing. Advisories survive restarts with `--db`. The per-node EWMA
state starts cold after a restart, so advisories emitted before the warmup
readings complete are `low` confidence and route to
`needs_human_inspection`.

## Configuration

| Flag | Environment | Default |
| --- | --- | --- |
| `--db <path>` / `--db=<path>` | `NIXY_DB_PATH` | unset: latest 128 readings and config state in memory |
| `--device <path>` (repeatable) | — | no node is watched |
| `--drop-first-ack` | — | off |
| `--ota-trusted-keys <path>` | — | unset: OTA disabled |
| `--ota-max-package-bytes <n>` | — | `67108864` |
| `--chunk-size <n>` | — | `16384` (`1..=65536`) |
| `--heartbeat-timeout-ms <n>` | — | `15000` |
| `--heartbeat-sweep-ms <n>` | — | `1000` |
| `--advisory-model-package <path>` / `--advisory-model-package=<path>` | — | unset: advisory inference disabled |
| `--advisory-canary-node <32 hex>` / `--advisory-canary-node=<32 hex>` | — | unset: all nodes scored; requires `--advisory-model-package` |
| `--readings-max-rows <n>` / `--readings-max-rows=<n>` | `NIXY_READINGS_MAX_ROWS` | `10000000` (must be > 0) |
| `--advisories-max-rows <n>` / `--advisories-max-rows=<n>` | `NIXY_ADVISORIES_MAX_ROWS` | `100000` (must be > 0) |

- `--db` stores readings, faults, desired configs, node-confirmed applied
  configs, OTA state, and advisories in SQLite through `crates/storage` so they
  survive restarts. When unset the server keeps the latest 128 readings, the
  desired/applied config state, and the latest 128 advisories in memory.
  Flags win over environment variables; empty flag values and unknown flags
  are rejected.
- `--readings-max-rows` and `--advisories-max-rows` cap the SQLite `readings`
  and `advisories` tables with oldest-first eviction in the same transaction
  as the insert (see [Advisory inference](#advisory-inference)). Without
  `--db` the bounded in-memory windows stay at 128 entries and the SQLite caps
  do not apply.
- `--drop-first-ack` is bench-only fault injection: the first telemetry query
  after startup is committed and then its ack reply is dropped. A single-record
  query logs `Bench fault: dropped ack node=<32 hex> record=<32 hex>`; a batch
  of `k > 1` records logs `Bench fault: dropped ack node=<32 hex> records=<k>`,
  and the whole batch reply is dropped, so the replay check can prove
  idempotent retry after a lost acknowledgment. Leave it off outside the bench.
- A positional `host:port` sets the loopback HTTP bind address (default
  `127.0.0.1:8080`); non-loopback addresses are rejected.

The gateway side of the contract is configured with `--spool <path>` /
`--spool=<path>` / `NIXY_SPOOL_PATH` (default `nixy-gateway-spool.db`) and
`--spool-max-rows <n>` / `--spool-max-rows=<n>` / `NIXY_SPOOL_MAX_ROWS`
(default `10000`); see
[`apps/edge-gateway/README.md`](../edge-gateway/README.md). `bench/check.sh`,
`bench/check-config.sh`, and `bench/check-readiness.sh` pass a per-run
temporary `--spool` and `--db` path, and `bench-controller` gives its managed
gateway and server a per-run temporary directory for the same files, reused
across restarts within a run.

`/readings` serves the latest 128 readings as JSON with `Cache-Control:
no-store` and `x-telemetry-status` (`waiting`/`live`/`stale` at 5 s). See
[Reporting configuration](#reporting-configuration) for `/config` and
`/config/desired`, and [Advisory inference](#advisory-inference) for
`/advisories`.

See the
[local bench guide](../../docs/development.md#running-the-local-bench).
