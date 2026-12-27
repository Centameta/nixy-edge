# Edge gateway

Relays telemetry bytes unchanged between Zenoh keys in the local bench through
a durable Turso spool.

## Spool and acknowledgment

- Subscribes to `bench/nodes/telemetry` and commits every valid version-1
  `Telemetry` frame to the spool before forwarding anything. Invalid and
  non-telemetry frames are logged and dropped.
- Sends the lowest-`seq` pending frame unchanged on `bench/gateway/telemetry`
  as a Zenoh `get` query with a 2 s timeout. One query is in flight at a time,
  oldest first.
- Deletes the row only after a reply decodes as a version-2 `Ack` whose node
  matches the row and whose `records` list contains the row's record ID. Any
  other reply (timeout, no reply, `reply_err`, malformed, wrong node, or a
  missing record) leaves the row pending.
- Retries an unacknowledged row with backoff 500 ms, 1 s, 2 s, 4 s, then 5 s
  capped, logging `Uplink unavailable ...` at most once per second. A matching
  ack resets the backoff and immediately drains the next pending row.
- Rows are keyed by `(node_id, record_id)`; a duplicate sample keeps the
  original row, payload, and timestamps. When the spool is full, the oldest
  rows by `seq` are evicted in the same transaction as the new insert and
  logged. A row is never deleted before its ack is decoded.

## Configuration

| Flag | Environment | Default |
| --- | --- | --- |
| `--spool <path>` / `--spool=<path>` | `NIXY_SPOOL_PATH` | `nixy-gateway-spool.db` |
| `--spool-max-rows <n>` / `--spool-max-rows=<n>` | `NIXY_SPOOL_MAX_ROWS` | `10000` |

Flags win over environment variables. Empty flag values, zero `max_rows`, and
unknown flags are rejected. `ZENOH_CONFIG` selects the Zenoh configuration file
as before.

The gateway startup line is `Relaying node telemetry through durable spool
<path> (max_rows=N, pending=M)`. `bench/check.sh`, `bench/check-readiness.sh`,
`bench/check-config.sh`, and `bench-controller` pass a fresh `--spool` path
(and `--db` to `fleet-server`) under a per-run temporary directory so bench
runs stay isolated.

See the [local bench guide](../../docs/development.md#running-the-local-bench).
