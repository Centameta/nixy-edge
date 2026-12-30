# Node simulator

Publishes one repeatable temperature sequence over Zenoh using `wire-protocol`,
or replays a dataset JSONL file with `--replay`. Multiple nodes and reporting
revision confirmation are planned. See the
[local bench guide](../../docs/development.md#running-the-local-bench).

## Replay mode

`node-sim --replay <dataset.jsonl> [--interval-ms <n>]` publishes each row of
a schema-1 dataset ([`docs/m5-scale-analytics.md`](../../docs/m5-scale-analytics.md)
§4.2.1) once as an ordinary v1 `Telemetry` frame and then exits.
`--interval-ms` sets the delay between frames in milliseconds (default 1000)
and takes precedence over `NIXY_INTERVAL_MS`.

Replay preserves each row's `node`, `record`, and `temperature_centi_c` on the
wire and ignores `label`, `source`, and `received_at_ms`. Rows are still
validated against the dataset schema (32 lowercase hex node and record IDs,
`i16` temperature, `normal`/`anomaly`/`unlabeled` label, `synthetic`/`recorded`
source, no unknown fields); the first invalid line is reported with its line
number and a non-zero exit. Rows are published in file order. After the last
frame node-sim closes the Zenoh session, logs `Replayed N readings`, and exits.
Replay does not subscribe to reporting config and does not read
`NIXY_RECORD_PREFIX` or `NIXY_NODE_ID`.

`bench/fixtures/analytics/advisory-replay-v1.jsonl` is the advisory replay
fixture: two nodes with a normal prefix, medium/high in-envelope drift, and a
novel excursion.

## Record identity across restarts

Every telemetry record ID is 16 bytes: an 8-byte boot prefix in the high bytes
and a per-process sequence starting at 1 in the low bytes
(`record_id(prefix, sequence)`). The fleet server deduplicates on
`(node, record)`, so record identity across a restart depends entirely on the
prefix.

- **Default (unset):** the prefix is the process start time in microseconds,
  so each restart gets a disjoint ID space and its records commit as new rows.
- **Pinned `NIXY_RECORD_PREFIX`:** accepts a decimal value or `0x` hex and
  pins the prefix. The sequence still restarts at 1 on every process start, so
  restarting with the same prefix re-emits record IDs that were already
  published. The fleet server acknowledges them with `outcome=duplicate`, adds
  no rows, and leaves the stored values unchanged. Use a fresh prefix (or leave
  the variable unset) to publish new records after a restart.

`bench/check-restart.sh` verifies the reused-prefix duplicate path, a
fresh-prefix restart, and a full gateway/server/node reboot.

`NIXY_INTERVAL_MS` sets the publish interval in milliseconds (default 1000;
`--interval-ms` overrides it) and `NIXY_NODE_ID` overrides the
32-hex-character node ID.
