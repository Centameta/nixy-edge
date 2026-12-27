#!/usr/bin/env bash
# Verifies durable replay across a fleet-server outage, an abrupt gateway
# restart, and a lost-ack retry: every spooled record must reach /readings
# exactly once and the faulted record must be retried and deduplicated.
set -euo pipefail
export LC_ALL=C

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
source bench/lib.sh
cargo build --locked --bins
bin_dir="${CARGO_TARGET_DIR:-target}/debug"
setup_logs
BENCH_LOGS=(gateway1 gateway2 server server2 node)
bench_exit_context="during the replay check"

min_spooled=8
min_outage=3
window_limit=128

fail() {
    printf '%s\n' "$*" >&2
    exit 1
}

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

# Counts stdin lines with bash so the check needs no wc/awk/python.
count_lines() {
    local n=0 _
    while IFS= read -r _; do
        n=$((n + 1))
    done
    printf '%d\n' "$n"
}

# Writes /readings headers and body into the log directory.
fetch_readings() {
    request -D "$logs/readings.headers" -o "$logs/readings.body" "http://$1/readings"
}

# True when the captured /readings headers report live telemetry.
is_live() {
    grep -qiE '^x-telemetry-status:[[:space:]]*live' "$logs/readings.headers"
}

# Prints each match of a JSON record field from the captured body.
body_record_matches() {
    { grep -o '"record":\[[0-9,]*\]' "$logs/readings.body" || true; }
}

# Prints the record IDs matched by a sed -E substitution from a named log.
extract_records() {
    local log="$1" pattern="$2"
    sed -nE "$pattern" "$logs/$log.log"
}

spooled_records() {
    local log
    for log in "$@"; do
        extract_records "$log" 's/^Spooled node=[0-9a-f]{32} record=([0-9a-f]{32})$/\1/p'
    done
}

acked_records() {
    local log
    for log in "$@"; do
        extract_records "$log" 's/^Acked node=[0-9a-f]{32} record=([0-9a-f]{32}) pending=[0-9]+$/\1/p'
    done
}

committed_records() {
    local outcome="$1" log
    shift
    for log in "$@"; do
        extract_records "$log" 's/^Committed node=[0-9a-f]{32} record=([0-9a-f]{32}) outcome='"$outcome"'$/\1/p'
    done
}

fault_records() {
    local log
    for log in "$@"; do
        extract_records "$log" 's/^Bench fault: dropped ack node=[0-9a-f]{32} record=([0-9a-f]{32})$/\1/p'
    done
}

# Converts a 32-hex record ID to the decimal JSON array /readings returns.
record_json() {
    local hex="$1" out="" i byte
    for ((i = 0; i < 32; i += 2)); do
        byte="${hex:i:2}"
        if [[ -n "$out" ]]; then
            out="${out},$((16#$byte))"
        else
            out="$((16#$byte))"
        fi
    done
    printf '[%s]' "$out"
}

# Converts hex record IDs read from stdin to sorted JSON arrays.
records_to_json_arrays() {
    local id
    while IFS= read -r id; do
        record_json "$id"
        printf '\n'
    done
}

start gateway1 bench/gateway.json5 "$bin_dir/edge-gateway" --spool "$logs/spool.db"
gateway1_pid=$!
start server bench/client.json5 "$bin_dir/fleet-server" --db "$logs/fleet.db" 127.0.0.1:0
server1_pid=$!

addr1=""
deadline=$((SECONDS + 15))
while ((SECONDS < deadline)); do
    require_alive "$server1_pid" fleet-server
    require_alive "$gateway1_pid" edge-gateway
    addr1="$(server_addr server)"
    [[ -n "$addr1" ]] && break
    sleep 0.1
done
[[ -n "$addr1" ]] || fail "Fleet server did not report a listening address"
sleep 0.5

start node bench/client.json5 env NIXY_RECORD_PREFIX=0 NIXY_INTERVAL_MS=250 "$bin_dir/node-sim"
node_pid=$!

# Phase 1: wait for at least three live readings, then count Spooled lines.
deadline=$((SECONDS + 30))
ready=0
count=0
while ((SECONDS < deadline)); do
    require_alive "$server1_pid" fleet-server
    require_alive "$gateway1_pid" edge-gateway
    require_alive "$node_pid" node-sim
    if fetch_readings "$addr1" 2>/dev/null; then
        count="$(body_record_matches | count_lines)"
        if ((count >= 3)) && is_live; then
            ready=1
            break
        fi
    fi
    sleep 0.1
done
((ready)) || fail "Timed out waiting for at least 3 live readings before the outage"

# Wait for an idle gateway between records so the server kill does not land
# inside a commit/ack round trip, then take the Spooled baseline N1.
deadline=$((SECONDS + 10))
n1=""
idle_pattern='^Acked node=[0-9a-f]{32} record=[0-9a-f]{32} pending=0$'
while ((SECONDS < deadline)); do
    require_alive "$server1_pid" fleet-server
    require_alive "$gateway1_pid" edge-gateway
    if grep -qE "$idle_pattern" <<< "$(sed -n '$p' "$logs/gateway1.log")"; then
        n1="$(spooled_records gateway1 | count_lines)"
        if grep -qE "$idle_pattern" <<< "$(sed -n '$p' "$logs/gateway1.log")" &&
            [[ "$(spooled_records gateway1 | count_lines)" == "$n1" ]]; then
            break
        fi
        n1=""
    fi
    sleep 0.05
done
[[ -n "$n1" ]] || fail "Gateway did not reach an idle pending=0 state before the outage"

# Phase 2: cut the uplink while the node keeps publishing into the spool.
kill -9 "$server1_pid" 2>/dev/null || true
wait "$server1_pid" 2>/dev/null || true

deadline=$((SECONDS + 10))
outage_ready=0
while ((SECONDS < deadline)); do
    require_alive "$gateway1_pid" edge-gateway
    require_alive "$node_pid" node-sim
    now="$(spooled_records gateway1 | count_lines)"
    if ((now >= n1 + min_outage)); then
        outage_ready=1
        break
    fi
    sleep 0.1
done
((outage_ready)) || fail "Timed out waiting for $min_outage more Spooled records after the fleet server was killed"

# Phase 3: crash the gateway and restart it with the same spool while the
# fleet server is still down.
kill -9 "$gateway1_pid" 2>/dev/null || true
wait "$gateway1_pid" 2>/dev/null || true
spooled_records gateway1 | sed -n "$((n1 + 1)),\$p" > "$logs/outage.ids"
outage_count="$(count_lines < "$logs/outage.ids")"
if ((outage_count < min_outage)); then
    fail "Expected at least $min_outage records in the outage window, found $outage_count"
fi
sleep 0.5
start gateway2 bench/gateway.json5 "$bin_dir/edge-gateway" --spool "$logs/spool.db"
gateway2_pid=$!

# Phase 4: restore the fleet server with the same database and drop the first
# acknowledgment after startup to force an idempotent retry.
start server2 bench/client.json5 "$bin_dir/fleet-server" --db "$logs/fleet.db" --drop-first-ack 127.0.0.1:0
server2_pid=$!

deadline=$((SECONDS + 15))
addr2=""
while ((SECONDS < deadline)); do
    require_alive "$gateway2_pid" edge-gateway
    require_alive "$server2_pid" fleet-server
    addr2="$(server_addr server2)"
    [[ -n "$addr2" ]] && break
    sleep 0.1
done
[[ -n "$addr2" ]] || fail "Restarted fleet server did not report a listening address"

# Phase 5: wait until /readings is live and caught up with every Spooled line.
deadline=$((SECONDS + 30))
caught_up=0
total_spooled=0
count=0
while ((SECONDS < deadline)); do
    require_alive "$gateway2_pid" edge-gateway
    require_alive "$server2_pid" fleet-server
    require_alive "$node_pid" node-sim
    total_spooled="$(spooled_records gateway1 gateway2 | count_lines)"
    if ((total_spooled > window_limit)); then
        fail "Spooled record count $total_spooled exceeds the $window_limit-reading /readings window; the replay check timing changed"
    fi
    if fetch_readings "$addr2" 2>/dev/null; then
        count="$(body_record_matches | count_lines)"
        if ((count == total_spooled)) && is_live; then
            caught_up=1
            break
        fi
    fi
    sleep 0.2
done
((caught_up)) || fail "Timed out waiting for /readings ($count records) to match $total_spooled Spooled records after the restart"

# Stop the node once the replay caught up so the final assertions see a fixed
# record set, then wait for every spooled record to be acknowledged.
kill "$node_pid" 2>/dev/null || true
wait "$node_pid" 2>/dev/null || true

deadline=$((SECONDS + 30))
drained=0
acked_total=0
while ((SECONDS < deadline)); do
    require_alive "$gateway2_pid" edge-gateway
    require_alive "$server2_pid" fleet-server
    total_spooled="$(spooled_records gateway1 gateway2 | count_lines)"
    if ((total_spooled > window_limit)); then
        fail "Spooled record count $total_spooled exceeds the $window_limit-reading /readings window; the replay check timing changed"
    fi
    acked_total="$(acked_records gateway1 gateway2 | count_lines)"
    if fetch_readings "$addr2" 2>/dev/null; then
        count="$(body_record_matches | count_lines)"
        if ((count == total_spooled)) && ((acked_total == total_spooled)) && is_live; then
            drained=1
            break
        fi
    fi
    sleep 0.1
done
((drained)) || fail "Timed out waiting for the spool to drain (readings=$count spooled=$total_spooled acked=$acked_total)"

if ! fetch_readings "$addr2" 2>/dev/null; then
    fail "Final GET /readings failed"
fi
is_live || fail "Final /readings response is not live"

# Assertions.
spooled_records gateway1 gateway2 > "$logs/spooled.ids"
spooled_count="$(count_lines < "$logs/spooled.ids")"
if ((spooled_count < min_spooled)); then
    fail "Expected at least $min_spooled Spooled records, found $spooled_count"
fi
if ((spooled_count > window_limit)); then
    fail "Spooled record count $spooled_count exceeds the $window_limit-reading /readings window; the replay check timing changed"
fi
spooled_dups="$(sort "$logs/spooled.ids" | uniq -d)"
if [[ -n "$spooled_dups" ]]; then
    fail "Spooled record IDs are not distinct: $spooled_dups"
fi
sort "$logs/spooled.ids" > "$logs/spooled.sorted"

readings_count="$(body_record_matches | count_lines)"
if ((readings_count != spooled_count)); then
    fail "/readings has $readings_count records but the gateway logs have $spooled_count Spooled records"
fi
duplicate_rows="$(body_record_matches | sort | uniq -d | count_lines)"
if ((duplicate_rows != 0)); then
    fail "Duplicate records in /readings: $duplicate_rows duplicate rows"
fi

body_record_matches | sed 's/^"record"://' | sort > "$logs/readings.records"
records_to_json_arrays < "$logs/spooled.sorted" | sort > "$logs/spooled.arrays"
missing_from_readings="$(comm -23 "$logs/spooled.arrays" "$logs/readings.records")"
if [[ -n "$missing_from_readings" ]]; then
    fail "Spooled records missing from /readings: $missing_from_readings"
fi
unexpected_readings="$(comm -13 "$logs/spooled.arrays" "$logs/readings.records")"
if [[ -n "$unexpected_readings" ]]; then
    fail "/readings has records that were never spooled: $unexpected_readings"
fi

acked_records gateway1 gateway2 | sort | uniq > "$logs/acked.sorted"
missing_acks="$(comm -23 "$logs/spooled.sorted" "$logs/acked.sorted")"
if [[ -n "$missing_acks" ]]; then
    fail "Spooled records without an Acked line: $missing_acks"
fi

committed_records new server server2 | sort | uniq > "$logs/server.new"
missing_new="$(comm -23 "$logs/spooled.sorted" "$logs/server.new")"
if [[ -n "$missing_new" ]]; then
    fail "Server log has no outcome=new line for spooled records: $missing_new"
fi

committed_records duplicate server server2 | sort > "$logs/server.duplicate"
duplicate_outcomes="$(count_lines < "$logs/server.duplicate")"
if ((duplicate_outcomes < 1)); then
    fail "Server log has no outcome=duplicate line; the lost-ack retry did not happen"
fi

fault_records server server2 > "$logs/fault.ids"
fault_count="$(count_lines < "$logs/fault.ids")"
if ((fault_count != 1)); then
    fail "Expected exactly one 'Bench fault: dropped ack' line in the server log, found $fault_count"
fi
faulted="$(sed -n '1p' "$logs/fault.ids")"
if ! grep -qxF "$faulted" "$logs/spooled.sorted"; then
    fail "Faulted record $faulted was never spooled"
fi
other_duplicates="$(grep -vxF "$faulted" "$logs/server.duplicate" || true)"
if [[ -n "$other_duplicates" ]]; then
    fail "Server log reports outcome=duplicate for records other than the faulted record $faulted: $other_duplicates"
fi

uplink_line="$( { grep -nE "^Uplink unavailable for node=[0-9a-f]{32} record=${faulted};" "$logs/gateway2.log" || true; } | sed -n '1s/:.*//p' )"
acked_line="$( { grep -nE "^Acked node=[0-9a-f]{32} record=${faulted} pending=[0-9]+$" "$logs/gateway2.log" || true; } | sed -n '1s/:.*//p' )"
if [[ -z "$uplink_line" ]]; then
    fail "Restarted gateway log has no 'Uplink unavailable' line for the faulted record $faulted"
fi
if [[ -z "$acked_line" ]]; then
    fail "Restarted gateway log has no 'Acked' line for the faulted record $faulted"
fi
if ((uplink_line >= acked_line)); then
    fail "Restarted gateway log shows 'Uplink unavailable' at line $uplink_line, not before 'Acked' at line $acked_line, for the faulted record $faulted"
fi

records_to_json_arrays < "$logs/outage.ids" | sort > "$logs/outage.arrays"
missing_outage="$(comm -23 "$logs/outage.arrays" "$logs/readings.records")"
if [[ -n "$missing_outage" ]]; then
    fail "Records committed during the outage are missing from /readings: $missing_outage"
fi

if ! page="$(request "http://$addr2/" 2>/dev/null)" ||
    [[ "$page" != *"<title>Nixy Edge Dashboard</title>"* ]]; then
    fail "Dashboard HTML with <title>Nixy Edge Dashboard</title> is not served at the fleet server root"
fi

echo "Replay bench passed: $spooled_count records committed, $outage_count during outage, $duplicate_rows duplicates, $fault_count lost-ack retry"
