# Fleet server

Receives forwarded Zenoh telemetry, acknowledges durable commits, serves
native-to-native config control on `bench/gateway/config`, and serves recent
readings and reporting configuration over a loopback HTTP API.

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
| `delayed` | A reading follows the previous one after more than 1.5 intervals. |
| `out_of_range` | The value is outside `sensor.valid_range`. |
| `silent` | Nothing arrives for more than 3 intervals. It replaces `dropped` and `delayed` for the same gap. |

`GET /faults` serves the latest 128 faults as JSON, oldest first, each with
`fault_id`, `kind`, `node`, `record`, `detected_at_ms` and `detail`. The
[fault ID](../../docs/sim-slice.md#fault-scenarios) is unique, so a retried or
replayed reading never adds a second record. With `--db`, faults are stored
next to the readings.

Limits: a node that has never reported is not silent. An uplink outage longer
than 3 intervals also counts as silence, because the server cannot tell the
two apart. A confirmed interval is held in memory, so after a server restart
the description's interval applies until the node confirms a new one.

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
- `POST /config` takes the same JSON object and rejects zero `revision` or
  `interval_ms` with `400`. It is monotonic and durable: a post is accepted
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
    not 16 bytes, or zero `revision`/`interval_ms`. `desired` and `applied`
    are null.
  - `error`: storage or publish failure; `desired` and `applied` carry the
    last known snapshot and the phone leaves the request pending and retries.
  - Queries take the same lock as `POST /config` and `AppliedConfig` ingest,
    so concurrent requests serialize and desired never moves backwards.
  - Logs: `Config request accepted node=<32 hex> base=<b> revision=<r> interval_ms=<m>`;
    `Config request conflict node=<32 hex> base=<b> revision=<r> reason=<base_mismatch|revision_not_newer> current_desired=<r|none> current_applied=<r|none>`;
    `Config request invalid [node=... base=... revision=... interval_ms=...] detail=<detail>`;
    `Config request error node=<32 hex> base=<b> revision=<r> interval_ms=<m> detail=<detail>`.

## Configuration

| Flag | Environment | Default |
| --- | --- | --- |
| `--db <path>` / `--db=<path>` | `NIXY_DB_PATH` | unset: latest 128 readings and config state in memory |
| `--device <path>` (repeatable) | — | no node is watched |
| `--drop-first-ack` | — | off |

- `--db` stores readings, faults, desired configs and node-confirmed applied
  configs in SQLite through `crates/storage` so they survive restarts. When
  unset the server keeps the latest 128 readings and the desired/applied
  config state in memory. Flags win over environment variables; empty flag
  values and unknown flags are rejected.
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
`/config/desired`.

See the
[local bench guide](../../docs/development.md#running-the-local-bench).
