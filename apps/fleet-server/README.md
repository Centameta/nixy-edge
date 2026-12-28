# Fleet server

Receives forwarded Zenoh telemetry, acknowledges durable commits, and serves
recent readings over a loopback HTTP API.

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

## Configuration

| Flag | Environment | Default |
| --- | --- | --- |
| `--db <path>` / `--db=<path>` | `NIXY_DB_PATH` | unset: latest 128 readings in memory |
| `--device <path>` (repeatable) | — | no node is watched |
| `--drop-first-ack` | — | off |

- `--db` stores readings in SQLite through `crates/storage` so they survive
  restarts. When unset the server keeps the latest 128 readings in memory.
  Flags win over environment variables; empty flag values and unknown flags
  are rejected.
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
no-store` and `x-telemetry-status` (`waiting`/`live`/`stale` at 5 s). `/config`
publishes desired reporting configurations and reports node-confirmed applied
configs.

See the
[local bench guide](../../docs/development.md#running-the-local-bench).
