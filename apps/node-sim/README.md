# Node simulator

Publishes one repeatable temperature sequence over Zenoh using `wire-protocol`.
Multiple nodes and reporting revision confirmation are planned. See the
[local bench guide](../../docs/development.md#running-the-local-bench).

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

`NIXY_INTERVAL_MS` sets the publish interval in milliseconds (default 1000) and
`NIXY_NODE_ID` overrides the 32-hex-character node ID.
