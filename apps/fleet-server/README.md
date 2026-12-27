# Fleet server

Receives forwarded Zenoh telemetry, acknowledges durable commits, and serves
recent readings over a loopback HTTP API.

- `--db <path>` / `--db=<path>` / `NIXY_DB_PATH` stores readings in SQLite
  through `crates/storage` so they survive restarts. When unset the server
  keeps the latest 128 readings in memory.
- The server declares a Zenoh queryable on `bench/gateway/telemetry` and
  replies with a version-2 `Ack` only after the reading is committed. The
  legacy pub/sub subscriber remains until M1-4.
- `--drop-first-ack` is a bench-only fault injection flag that drops the first
  acknowledgment after startup; it is off by default.
- `/readings` serves the latest 128 readings as JSON with
  `Cache-Control: no-store` and `x-telemetry-status` (`waiting`/`live`/`stale`
  at 5 s). `/config` publishes desired reporting configurations and reports
  node-confirmed applied configs.

See the
[local bench guide](../../docs/development.md#running-the-local-bench).
