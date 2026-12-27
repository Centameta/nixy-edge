# Fleet server

Receives forwarded Zenoh telemetry, acknowledges durable commits, and serves
recent readings over a loopback HTTP API.

## Ingest and acknowledgment

- The server declares a Zenoh queryable on `bench/gateway/telemetry`; it is
  the only telemetry ingest path. A query payload that does not decode as a
  version-1 `Telemetry` frame is answered with `reply_err` and never stored.
- The server commits each reading through `crates/storage` (or the in-memory
  window when no database is configured) and replies with a version-2 `Ack` on
  the same key only after the commit succeeds. A storage failure replies
  `reply_err` and is never acknowledged; a duplicate `(node, record)` is still
  acknowledged because the row is already durable.
- The gateway (`apps/edge-gateway`) keeps each record in its Turso spool until
  it decodes that ack, and deletes the spool row only after the ack. A timeout,
  error reply, or non-matching ack leaves the row pending for retry, and the
  server's `(node, record)` key deduplicates the replay.

## Configuration

| Flag | Environment | Default |
| --- | --- | --- |
| `--db <path>` / `--db=<path>` | `NIXY_DB_PATH` | unset: latest 128 readings in memory |
| `--drop-first-ack` | — | off |

- `--db` stores readings in SQLite through `crates/storage` so they survive
  restarts. When unset the server keeps the latest 128 readings in memory.
  Flags win over environment variables; empty flag values and unknown flags
  are rejected.
- `--drop-first-ack` is bench-only fault injection: the first telemetry query
  after startup is committed and then its ack reply is dropped (logging
  `Bench fault: dropped ack node=<32 hex> record=<32 hex>`), so the replay
  check can prove idempotent retry after a lost acknowledgment. Leave it off
  outside the bench.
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
