# Edge gateway

Relays node telemetry bytes unchanged between Zenoh keys in the local bench
through a durable Turso spool, with an optional UART field-link transport for
nodes on a serial port or FIFO.

## Spool and acknowledgment

- Subscribes to `bench/nodes/telemetry` and commits every valid version-1
  `Telemetry` frame to the spool before forwarding anything. Invalid and
  non-telemetry frames are logged and dropped.
- With the default batch size of 1, sends the lowest-`seq` pending frame
  unchanged on `bench/gateway/telemetry` as a Zenoh `get` query with a 2 s
  timeout. One query is in flight at a time, oldest first.
- Batching: with `--spool-batch-max <n>` above 1, takes up to `n` lowest-`seq`
  pending rows for the node of the oldest pending row (an ack names one node),
  logs `Batch query node=<32 hex> records=<k>`, and sends their stored frames
  concatenated in `seq` order in one query. A matching version-2 `Ack` deletes
  every selected row whose record ID it lists, logging
  `Acked node=<32 hex> record=<32 hex> pending=<m>` per deleted row and
  `Batch ack node=<32 hex> records=<k> pending=<m>` once, where `k` is the
  number of rows that ack deleted; unlisted rows stay pending. A missing,
  wrong-node, or non-matching ack leaves all selected rows pending. The
  default of 1 keeps the single-frame behaviour and log lines exactly as
  above. Upgrade the fleet server before enabling a batch size above 1: an old
  server rejects a multi-frame query as invalid and never acks it.
- Deletes the row only after a reply decodes as a version-2 `Ack` whose node
  matches the row and whose `records` list contains the row's record ID. Any
  other reply (timeout, no reply, `reply_err`, malformed, wrong node, or a
  missing record) leaves the row pending.
- Retries an unacknowledged row with backoff 500 ms, 1 s, 2 s, 4 s, then 5 s
  capped, logging `Uplink unavailable ...` at most once per second. A matching
  ack resets the backoff and immediately drains the next pending row.
- Rows are keyed by `(node_id, record_id)`; a duplicate sample keeps the
  original row, payload, and timestamps and evicts nothing. Two caps bound the
  spool: `--spool-max-rows` and `--spool-max-bytes`, where `max_bytes` counts
  payload bytes (`SUM(length(payload))`); row overhead and database pages are
  extra. In the same transaction as a new insert, the oldest rows by `seq` are
  evicted until both caps hold, and each evicted row is logged with the cap
  that caused it: `Evicted oldest node=<32 hex> record=<32 hex> (spool
  max_rows=<n>)` or `(spool max_bytes=<m>)`. A single payload larger than
  `max_bytes` is deleted in the same transaction, not stored, and logged
  `Spool rejected node=<32 hex> record=<32 hex>: payload <n> bytes exceeds
  max_bytes=<m>`. A row is never deleted before its ack is decoded.
- Compaction: the spool database is opened with Turso's experimental vacuum
  feature (`Builder::new_local(path).experimental_vacuum(true)`), and
  `Spool::compact()` runs `VACUUM`. At startup the gateway compacts when the
  spool file length exceeds `4 * live_payload_bytes + 65536` and logs
  `Compacted spool <path> from <before> to <after> bytes`. Freed pages are
  reused between compactions, so the file is bounded by the historical
  high-water mark plus the byte cap. If a future turso update breaks the
  experimental vacuum feature, the fallback is the byte cap alone with the same
  documented bound.

## Field link

The field link is off by default; without `--field-link` (or
`NIXY_FIELD_LINK`) the gateway only subscribes to Zenoh and behaves exactly as
before. When configured, it opens the input and output paths as raw byte
streams: a character device such as `/dev/ttyUSB0` on hardware, or a FIFO in
the container bench. Baud and line settings are applied outside the process
(for example `stty -F /dev/ttyUSB0 115200 cs8 -cstopb -parenb raw -echo`); the
gateway does not configure termios.

- **Input:** bytes are split on `\n` and each complete line (which must end in
  `\r\n`) is decoded with `wire_protocol::decode_uart_line`. `TELEMETRY` lines
  go through the same spool commit path as Zenoh samples and log the identical
  `Spooled`, `Duplicate`, `Evicted`, and `Spool rejected` lines. Each telemetry
  line keeps the UTC time the reader got it from the field link, so a slow
  spool or uplink step does not make it look late to fault detection. `APPLIED`
  lines are published on `bench/nodes/config-applied` and logged
  `Applied config from field link node=<32 hex> revision=<n>`. Invalid,
  overlong, or unexpected lines are logged
  `Ignoring invalid field-link line: <error>` and dropped.
- **Output:** the gateway subscribes to `bench/nodes/config`; each valid
  `DesiredConfig` is written to the output path as `CONFIG <hex>\r\n` and
  logged `Field link config node=<32 hex> revision=<n> interval_ms=<n>`.
- **Reconnect:** an open failure or EOF logs
  `Field link unavailable: <path>: <reason>; retrying in 500 ms` and retries
  every 500 ms; a successful open logs `Field link open <path>`. The gateway
  never exits on link loss and keeps draining the spool to the uplink.
- **Scope:** the adapter covers framing, spooling, config bridging, and
  reconnects only. tty termios settings, UART electricals, and physical
  link-loss timing are covered by the hardware validation procedure in the M2
  plan.

## Configuration

| Flag | Environment | Default |
| --- | --- | --- |
| `--spool <path>` / `--spool=<path>` | `NIXY_SPOOL_PATH` | `nixy-gateway-spool.db` |
| `--spool-max-rows <n>` / `--spool-max-rows=<n>` | `NIXY_SPOOL_MAX_ROWS` | `10000` |
| `--spool-max-bytes <n>` / `--spool-max-bytes=<n>` | `NIXY_SPOOL_MAX_BYTES` | `16777216` |
| `--spool-batch-max <n>` / `--spool-batch-max=<n>` | `NIXY_SPOOL_BATCH_MAX` | `1` (allowed `1..=16`) |
| `--field-link <path>` / `--field-link=<path>` | `NIXY_FIELD_LINK` | unset: no field link |
| `--field-link-out <path>` / `--field-link-out=<path>` | `NIXY_FIELD_LINK_OUT` | the `--field-link` path |

Flags win over environment variables. Empty flag values, missing flag values,
zero `max_rows`, zero `max_bytes`, batch sizes outside `1..=16` (zero, above
16, or non-integer), unknown flags, and `--field-link-out` (or
`NIXY_FIELD_LINK_OUT`) without a field-link input path are rejected. Empty
environment values are treated as unset. `ZENOH_CONFIG` selects the Zenoh
configuration file as before.

The gateway startup line is `Relaying node telemetry through durable spool
<path> (max_rows=N, pending=M)`. When startup compaction runs it logs
`Compacted spool <path> from <before> to <after> bytes` first.
`bench/check.sh`, `bench/check-readiness.sh`,
`bench/check-config.sh`, and `bench-controller` pass a fresh `--spool` path
(and `--db` to `fleet-server`) under a per-run temporary directory so bench
runs stay isolated.

See the [local bench guide](../../docs/development.md#running-the-local-bench).
