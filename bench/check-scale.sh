#!/usr/bin/env bash
# Verifies the storage and ingestion measurement bench and the readings growth
# cap (§4.2.2): measures committed rows, database/WAL/spool bytes, elapsed
# time, rows/second, bytes/row, and 1/10/100 Hz projections for one and ten
# nodes; then a fresh server with --readings-max-rows 50 must keep only the
# newest 50 rows, serve only those on GET /readings, log the eviction, and
# leave the spool bounded.
set -euo pipefail
export LC_ALL=C.UTF-8

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
source bench/lib.sh
fail() {
    printf '%s\n' "$*" >&2
    exit 1
}
[[ -f apps/dashboard/dist/index.html ]] ||
    fail "Build the dashboard first: (cd apps/dashboard && trunk build --locked)"
cargo build --locked --bins
bin_dir="${CARGO_TARGET_DIR:-target}/debug"
setup_logs
BENCH_LOGS=(gateway-measure server-measure node-measure gateway-cap server-cap node-cap)
bench_exit_context="during the scale check"

measure_max_rows=5000
# Run well past the 100-row minimum so the full-schema fixed pages (about
# 80 KiB) amortize and database bytes/row stays inside the 50..=300 bound.
measure_target=650
cap_max_rows=50
cap_target=120
# The spool database and its SQLite sidecars stay far below the 16 MiB payload
# cap: Turso autocheckpoints its WAL near 4 MiB, so a 600-900 row run stays
# under this 8 MiB bound.
spool_bound=$((8 * 1024 * 1024))
device=devices/stm32-bme280/device.yaml

require_alive() {
    local pid="$1" name="$2"
    if ! kill -0 "$pid" 2>/dev/null; then
        fail "Bench process $name ($pid) exited $bench_exit_context"
    fi
}

# Prints the HTTP address reported in a named server log, if any.
server_addr() {
    sed -n 's/^Fleet HTTP API listening on //p' "$logs/$1.log"
}

# Waits until a named server logs its listening address and sets addr.
wait_server() {
    local name="$1" pid="$2" deadline=$((SECONDS + 15))
    addr=""
    while ((SECONDS < deadline)); do
        require_alive "$pid" fleet-server
        addr="$(server_addr "$name")"
        [[ -n "$addr" ]] && return 0
        sleep 0.05
    done
    fail "Fleet server $name did not report a listening address"
}

# Waits until a named gateway logs its spool startup line.
wait_gateway() {
    local name="$1" pid="$2" deadline=$((SECONDS + 15))
    while ((SECONDS < deadline)); do
        require_alive "$pid" edge-gateway
        if grep -Fq 'Relaying node telemetry' "$logs/$name.log"; then
            return 0
        fi
        sleep 0.05
    done
    fail "Gateway $name did not log its startup line"
}

# Stops a background process and reaps it.
stop_pid() {
    local pid="$1"
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
}

spooled_count() {
    local name="$1"
    { grep -cE '^Spooled node=[0-9a-f]{32} record=[0-9a-f]{32}$' "$logs/$name.log" || true; }
}

committed_new_count() {
    local name="$1"
    { grep -cE '^Committed node=[0-9a-f]{32} record=[0-9a-f]{32} outcome=new$' "$logs/$name.log" || true; }
}

acked_count() {
    local name="$1"
    { grep -cE '^Acked node=[0-9a-f]{32} record=[0-9a-f]{32} pending=[0-9]+$' "$logs/$name.log" || true; }
}

# Waits until a named server has committed at least want new readings.
wait_committed() {
    local server="$1" want="$2" spid="$3" gpid="$4"
    local deadline=$((SECONDS + 90)) n=0
    while ((SECONDS < deadline)); do
        require_alive "$gpid" edge-gateway
        require_alive "$spid" fleet-server
        n="$(committed_new_count "$server")"
        ((n >= want)) && return 0
        sleep 0.05
    done
    fail "Timed out waiting for $want committed readings in $server (have $n)"
}

# Waits until every spooled record has been committed and acknowledged, and
# the counts stay equal long enough to rule out a late in-flight frame.
wait_drained() {
    local gateway="$1" server="$2" gpid="$3" spid="$4"
    local deadline=$((SECONDS + 120)) stable=0 s=0 c=0 a=0
    while ((SECONDS < deadline)); do
        require_alive "$gpid" edge-gateway
        require_alive "$spid" fleet-server
        s="$(spooled_count "$gateway")"
        c="$(committed_new_count "$server")"
        a="$(acked_count "$gateway")"
        if ((s > 0 && s == c && s == a)); then
            stable=$((stable + 1))
            ((stable >= 10)) && return 0
        else
            stable=0
        fi
        sleep 0.05
    done
    fail "Timed out waiting for the spool to drain ($gateway/$server: spooled=$s committed=$c acked=$a)"
}

# Measurement phase: gateway + server with a 5000-row cap, publishing at 10 ms
# until at least measure_target readings commit.
start gateway-measure bench/gateway.json5 "$bin_dir/edge-gateway" --spool "$logs/measure-spool.db"
gateway_pid=$!
start server-measure bench/client.json5 "$bin_dir/fleet-server" \
    --db "$logs/measure-fleet.db" --readings-max-rows "$measure_max_rows" \
    --device "$device" 127.0.0.1:0
server_pid=$!
wait_server server-measure "$server_pid"
wait_gateway gateway-measure "$gateway_pid"

t0="$(python3 -c 'import time; print(time.monotonic())')"
start node-measure bench/client.json5 env NIXY_RECORD_PREFIX=0 NIXY_INTERVAL_MS=10 "$bin_dir/node-sim"
node_pid=$!
wait_committed server-measure "$measure_target" "$server_pid" "$gateway_pid"
stop_pid "$node_pid"
wait_drained gateway-measure server-measure "$gateway_pid" "$server_pid"
t1="$(python3 -c 'import time; print(time.monotonic())')"

sed -nE 's/^Committed node=[0-9a-f]{32} record=([0-9a-f]{32}) outcome=new$/\1/p' \
    "$logs/server-measure.log" >"$logs/measure-committed.ids"
committed_count="$(count_lines <"$logs/measure-committed.ids")"
spooled_total="$(spooled_count gateway-measure)"
acked_total="$(acked_count gateway-measure)"
((committed_count >= 100)) ||
    fail "Measurement committed $committed_count readings, fewer than 100"
((committed_count == spooled_total)) ||
    fail "Measurement committed count $committed_count does not match $spooled_total published (Spooled) records"
((acked_total == spooled_total)) ||
    fail "Measurement acked count $acked_total does not match $spooled_total published records"
duplicates="$(sort "$logs/measure-committed.ids" | uniq -d)"
[[ -z "$duplicates" ]] ||
    fail "Measurement committed records are not distinct: $duplicates"
duplicate_outcomes="$( { grep -cE '^Committed node=[0-9a-f]{32} record=[0-9a-f]{32} outcome=duplicate$' "$logs/server-measure.log" || true; } )"
((duplicate_outcomes == 0)) ||
    fail "Measurement server logged $duplicate_outcomes duplicate outcomes"

# Stop the server before measuring the database so the WAL can be checkpointed
# into a steady-state database size; the WAL bytes are recorded first.
stop_pid "$server_pid"
stop_pid "$gateway_pid"

python3 - "$logs/measure-fleet.db" "$logs/measure-spool.db" "$t0" "$t1" \
    "$committed_count" "$spool_bound" "$logs/measure.out" "$logs/measure.summary" <<'PY'
import os
import sqlite3
import sys

(db_path, spool_path, t0, t1, expected_text, bound_text, out_path,
 summary_path) = sys.argv[1:9]
expected = int(expected_text)
spool_bound = int(bound_text)

def fail(message):
    print(f"Scale check failed: {message}", file=sys.stderr)
    sys.exit(1)

wal_path = db_path + "-wal"
wal_bytes = os.path.getsize(wal_path) if os.path.exists(wal_path) else 0
spool_bytes = sum(
    os.path.getsize(path)
    for path in (spool_path, spool_path + "-wal", spool_path + "-shm")
    if os.path.exists(path)
)
if spool_bytes > spool_bound:
    fail(f"spool files are {spool_bytes} bytes, above the {spool_bound}-byte bound")

conn = sqlite3.connect(db_path)
try:
    rows = conn.execute("SELECT COUNT(*) FROM readings").fetchone()[0]
    distinct = conn.execute("SELECT COUNT(DISTINCT record_id) FROM readings").fetchone()[0]
    if rows != expected:
        fail(f"readings table has {rows} rows but {expected} records were published and committed")
    if distinct != rows:
        fail(f"readings table has {rows} rows but {distinct} distinct record IDs")
    # WAL mode keeps committed pages in -wal until a checkpoint; fold them in
    # so database bytes reflect steady-state storage for bytes/row.
    conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
finally:
    conn.close()
db_bytes = os.path.getsize(db_path)
if rows <= 0:
    fail("readings table is empty")
bytes_per_row = db_bytes / rows
if not 50 <= bytes_per_row <= 300:
    fail(
        f"{bytes_per_row:.1f} bytes/row is outside 50..=300 "
        f"(db {db_bytes} bytes, {rows} rows)"
    )
elapsed = float(t1) - float(t0)
if elapsed <= 0:
    fail(f"non-positive elapsed time {elapsed}")
rows_per_sec = rows / elapsed
projections = {}
for hz in (1, 10, 100):
    rows_per_day = 86_400 * hz
    mib_per_day = rows_per_day * bytes_per_row / (1024 * 1024)
    projections[hz] = (
        f"{rows_per_day} rows/day and {mib_per_day:.1f} MiB/day per node "
        f"(10 nodes: {rows_per_day * 10} rows/day and {mib_per_day * 10:.1f} MiB/day)"
    )
lines = [
    f"Scale measurement: {rows} rows in {elapsed:.1f} s ({rows_per_sec:.0f} rows/s), "
    f"db {db_bytes} bytes, wal {wal_bytes} bytes, spool {spool_bytes} bytes, "
    f"{bytes_per_row:.1f} bytes/row",
    f"Scale projection: 1 Hz: {projections[1]}",
    f"Scale projection: 10 Hz: {projections[10]}",
    f"Scale projection: 100 Hz: {projections[100]}",
]
with open(out_path, "w", encoding="utf-8") as handle:
    handle.write("\n".join(lines) + "\n")
summary = (
    f"{rows} rows in {elapsed:.1f} s ({rows_per_sec:.0f} rows/s), "
    f"{bytes_per_row:.0f} bytes/row, "
    f"1 Hz: {projections[1]}, 10 Hz: {projections[10]}, 100 Hz: {projections[100]}"
)
with open(summary_path, "w", encoding="utf-8") as handle:
    handle.write(summary)
PY
cat "$logs/measure.out"
for needle in '1 Hz:' '10 Hz:' '100 Hz:' 'per node' '10 nodes:'; do
    grep -Fq -- "$needle" "$logs/measure.out" ||
        fail "Scale measurement output is missing projection text: $needle"
done

# Cap phase: a fresh server with a 50-row cap must retain only the newest 50.
start gateway-cap bench/gateway.json5 "$bin_dir/edge-gateway" --spool "$logs/cap-spool.db"
cap_gateway_pid=$!
start server-cap bench/client.json5 "$bin_dir/fleet-server" \
    --db "$logs/cap-fleet.db" --readings-max-rows "$cap_max_rows" \
    --device "$device" 127.0.0.1:0
cap_server_pid=$!
wait_server server-cap "$cap_server_pid"
wait_gateway gateway-cap "$cap_gateway_pid"
cap_addr=$addr

start node-cap bench/client.json5 env NIXY_RECORD_PREFIX=0 NIXY_INTERVAL_MS=10 "$bin_dir/node-sim"
cap_node_pid=$!
wait_committed server-cap "$cap_target" "$cap_server_pid" "$cap_gateway_pid"
stop_pid "$cap_node_pid"
wait_drained gateway-cap server-cap "$cap_gateway_pid" "$cap_server_pid"

request -o "$logs/cap-readings.json" "http://$cap_addr/readings" ||
    fail "GET /readings failed for the capped server"
stop_pid "$cap_server_pid"
stop_pid "$cap_gateway_pid"

python3 - "$logs/cap-fleet.db" "$logs/cap-spool.db" "$logs/cap-readings.json" \
    "$logs/server-cap.log" "$cap_max_rows" "$cap_target" "$spool_bound" <<'PY'
import json
import os
import re
import sqlite3
import sys

(db_path, spool_path, readings_path, log_path, cap_text, target_text,
 bound_text) = sys.argv[1:8]
cap = int(cap_text)
target = int(target_text)
spool_bound = int(bound_text)

def fail(message):
    print(f"Scale check failed: {message}", file=sys.stderr)
    sys.exit(1)

committed_re = re.compile(
    r"^Committed node=[0-9a-f]{32} record=([0-9a-f]{32}) outcome=new$"
)
committed = []
with open(log_path, encoding="utf-8") as handle:
    for line in handle:
        match = committed_re.match(line.rstrip("\n"))
        if match:
            committed.append(match.group(1))
if len(committed) < target:
    fail(f"capped server committed {len(committed)} readings, fewer than {target}")
if len(committed) < 100:
    fail(f"capped server committed {len(committed)} readings, fewer than 100")
if len(set(committed)) != len(committed):
    fail("capped server committed duplicate record IDs")
oldest = committed[0]
newest = committed[-1]
expected = committed[-cap:]

conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
try:
    count = conn.execute("SELECT COUNT(*) FROM readings").fetchone()[0]
    db_records = [
        row[0].hex()
        for row in conn.execute("SELECT record_id FROM readings ORDER BY id ASC")
    ]
finally:
    conn.close()
if count != cap:
    fail(f"SELECT COUNT(*) FROM readings is {count}, expected {cap}")
if len(db_records) != cap:
    fail(f"readings table returned {len(db_records)} record IDs, expected {cap}")
if db_records != expected:
    fail("readings table does not hold exactly the newest capped records")
if oldest in db_records:
    fail(f"oldest committed record {oldest} was not evicted from readings")
if newest not in db_records:
    fail(f"newest committed record {newest} is missing from readings")

with open(readings_path, encoding="utf-8") as handle:
    readings = json.load(handle)
if not isinstance(readings, list):
    fail("GET /readings did not return a JSON array")
readings_records = [
    "".join(f"{byte:02x}" for byte in entry["record"]) for entry in readings
]
if len(readings_records) != cap:
    fail(f"GET /readings returned {len(readings_records)} records, expected {cap}")
if len(set(readings_records)) != cap:
    fail("GET /readings returned duplicate records")
if readings_records != expected:
    fail("GET /readings did not return exactly the newest capped records in order")
if oldest in readings_records:
    fail(f"oldest committed record {oldest} is still present in GET /readings")
if newest not in readings_records:
    fail(f"newest committed record {newest} is missing from GET /readings")

evicted_re = re.compile(
    r"^Evicted readings count=([0-9]+) \(readings max_rows=([0-9]+)\)$"
)
evicted_total = 0
eviction_lines = 0
with open(log_path, encoding="utf-8") as handle:
    for line in handle:
        match = evicted_re.match(line.rstrip("\n"))
        if match:
            count_text, max_text = match.groups()
            if int(max_text) != cap:
                fail(
                    f"eviction log line names max_rows={max_text}, expected {cap}: "
                    f"{line.strip()}"
                )
            evicted_total += int(count_text)
            eviction_lines += 1
if eviction_lines == 0:
    fail(f"server log has no 'Evicted readings count=<n> (readings max_rows={cap})' line")
expected_evicted = len(committed) - cap
if evicted_total != expected_evicted:
    fail(
        f"eviction log counts total {evicted_total}, expected {expected_evicted} "
        f"evicted rows"
    )

spool_bytes = sum(
    os.path.getsize(path)
    for path in (spool_path, spool_path + "-wal", spool_path + "-shm")
    if os.path.exists(path)
)
if spool_bytes > spool_bound:
    fail(f"spool files are {spool_bytes} bytes, above the {spool_bound}-byte bound")
print(
    f"Scale cap check: {count} rows retained from {len(committed)} committed, "
    f"{eviction_lines} eviction log lines ({evicted_total} evicted), "
    f"oldest {oldest} evicted, newest {newest} served, spool {spool_bytes} bytes"
)
PY

echo "Scale bench passed: $(<"$logs/measure.summary"), $cap_max_rows-row cap enforced, spool bounded"
