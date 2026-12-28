#!/usr/bin/env bash
# Verifies the spool capacity limits under an uplink outage: with a small
# payload-byte cap and with a small row cap, the gateway evicts the oldest
# records while the fleet server is down, logs each eviction with the cap that
# caused it, reports the capped pending count after a restart with the same
# spool, and after the server returns /readings holds only the newest capped
# records exactly once with the spool files bounded.
set -euo pipefail
export LC_ALL=C

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
source bench/lib.sh
cargo build --locked --bins
bin_dir="${CARGO_TARGET_DIR:-target}/debug"
setup_logs
BENCH_LOGS=(gateway1 gateway2 server1 server2 node)
bench_exit_context="during the capacity check"

# The node-sim telemetry frame is 36 bytes: version and message tag (2), node
# ID (16), record ID (16), and the varint temperature (2). A 288-byte payload
# cap therefore retains exactly eight frames, and the node publishes until
# twelve are spooled so the four oldest rows are evicted.
byte_max_bytes=288
byte_frame_bytes=36
byte_cap_records=$((byte_max_bytes / byte_frame_bytes))
byte_spool_target=12
row_max_rows=4
row_spool_target=8
default_max_rows=10000
# Fixed-run bound for the spool database plus its SQLite sidecars (db, -wal,
# -shm) measured with wc -c. The byte-cap run commits twelve records and eight
# acks (about 250 KiB of WAL frames on this container); the row-cap run commits
# eight records and four acks. Turso checkpoints its WAL near 4 MiB, so a
# bounded spool stays far below this 512 KiB bound.
spool_bound=$((512 * 1024))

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
    extract_records "$1" 's/^Spooled node=[0-9a-f]{32} record=([0-9a-f]{32})$/\1/p'
}

# Prints the record IDs evicted with the given cap reason from a named log.
evicted_records() {
    local log="$1" reason="$2"
    sed -nE "s/^Evicted oldest node=[0-9a-f]{32} record=([0-9a-f]{32}) \\(${reason}\\)\$/\\1/p" \
        "$logs/$log.log"
}

acked_records() {
    extract_records "$1" 's/^Acked node=[0-9a-f]{32} record=([0-9a-f]{32}) pending=[0-9]+$/\1/p'
}

committed_records() {
    local outcome="$1" log
    shift
    for log in "$@"; do
        extract_records "$log" 's/^Committed node=[0-9a-f]{32} record=([0-9a-f]{32}) outcome='"$outcome"'$/\1/p'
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

# Converts hex record IDs read from stdin to JSON arrays, one per line.
records_to_json_arrays() {
    local id
    while IFS= read -r id; do
        record_json "$id"
        printf '\n'
    done
}

# Total bytes of the spool database and any SQLite sidecars.
spool_bytes() {
    local path="$1" total=0 file size
    for file in "$path" "$path-wal" "$path-shm"; do
        [[ -e "$file" ]] || continue
        size="$(wc -c < "$file" | tr -d ' ')"
        total=$((total + size))
    done
    printf '%d\n' "$total"
}

# Runs one capacity variant. Args: name expected_pending eviction_reason
# spool_target expected_max_rows cap_flags... Sets result_pending,
# result_spooled, result_evicted, and result_bytes.
run_variant() {
    local name="$1" expected_pending="$2" reason="$3" spool_target="$4"
    local expected_max_rows="$5"
    shift 5
    local spool="$logs/$name-spool.db"
    local db="$logs/$name-fleet.db"
    local gateway1_pid gateway2_pid server1_pid server2_pid node_pid
    local addr1 addr2 startup_line startup_rows pending drained count total_acked
    local spooled_now spooled_count spooled_dups evicted_count all_evictions
    local expected_evicted evicted_dups oldest_evicted expected_count
    local bytes_restart bytes_final duplicate_rows readings_count
    local present_evicted missing_from_readings unexpected_readings
    local missing_acks extra_acks missing_new duplicate_outcomes
    local deadline

    start gateway1 bench/gateway.json5 "$bin_dir/edge-gateway" --spool "$spool" "$@"
    gateway1_pid=$!
    start server1 bench/client.json5 "$bin_dir/fleet-server" --db "$db" 127.0.0.1:0
    server1_pid=$!

    addr1=""
    deadline=$((SECONDS + 15))
    while ((SECONDS < deadline)); do
        require_alive "$gateway1_pid" edge-gateway
        require_alive "$server1_pid" fleet-server
        addr1="$(server_addr server1)"
        if [[ -n "$addr1" ]] && grep -Fq 'Relaying node telemetry' "$logs/gateway1.log"; then
            break
        fi
        sleep 0.1
    done
    [[ -n "$addr1" ]] || fail "Fleet server did not report a listening address for the $name variant"
    grep -Fq 'Relaying node telemetry' "$logs/gateway1.log" ||
        fail "Gateway did not log its startup line for the $name variant"

    # Phase 1: stop the fleet server before the node starts publishing, so
    # every published record spools and the caps decide what is retained.
    kill -9 "$server1_pid" 2>/dev/null || true
    wait "$server1_pid" 2>/dev/null || true

    start node bench/client.json5 env NIXY_RECORD_PREFIX=0 NIXY_INTERVAL_MS=150 "$bin_dir/node-sim"
    node_pid=$!

    deadline=$((SECONDS + 30))
    spooled_now=0
    while ((SECONDS < deadline)); do
        require_alive "$gateway1_pid" edge-gateway
        require_alive "$node_pid" node-sim
        spooled_now="$(spooled_records gateway1 | count_lines)"
        if ((spooled_now >= spool_target)); then
            break
        fi
        sleep 0.05
    done
    ((spooled_now >= spool_target)) ||
        fail "Timed out waiting for $spool_target Spooled records in the $name variant (saw $spooled_now)"

    # Stop the node once the spool overflowed, then let the gateway finish
    # handling frames that were already published.
    kill "$node_pid" 2>/dev/null || true
    wait "$node_pid" 2>/dev/null || true
    wait_log_quiet gateway1
    require_alive "$gateway1_pid" edge-gateway

    spooled_records gateway1 > "$logs/$name-spooled.ids"
    spooled_count="$(count_lines < "$logs/$name-spooled.ids")"
    ((spooled_count > expected_pending)) ||
        fail "Expected more than $expected_pending Spooled records in the $name variant, found $spooled_count"
    spooled_dups="$(sort "$logs/$name-spooled.ids" | uniq -d)"
    [[ -z "$spooled_dups" ]] || fail "Spooled record IDs are not distinct: $spooled_dups"

    evicted_records gateway1 "$reason" > "$logs/$name-evicted.ids"
    evicted_count="$(count_lines < "$logs/$name-evicted.ids")"
    ((evicted_count > 0)) ||
        fail "Gateway log has no 'Evicted oldest' line with ($reason) for the $name variant"
    all_evictions="$( { grep -cE '^Evicted oldest ' "$logs/gateway1.log" || true; } )"
    ((all_evictions == evicted_count)) ||
        fail "Gateway logged $all_evictions eviction lines but $evicted_count carry ($reason) for the $name variant"
    expected_evicted=$((spooled_count - expected_pending))
    ((evicted_count == expected_evicted)) ||
        fail "Expected $expected_evicted evictions for the $name variant, found $evicted_count"
    evicted_dups="$(sort "$logs/$name-evicted.ids" | uniq -d)"
    [[ -z "$evicted_dups" ]] || fail "Evicted record IDs are not distinct: $evicted_dups"
    oldest_evicted="$(sed -n "1,${evicted_count}p" "$logs/$name-spooled.ids")"
    [[ "$oldest_evicted" == "$(< "$logs/$name-evicted.ids")" ]] ||
        fail "Evicted records are not the oldest $evicted_count Spooled records for the $name variant"

    # Phase 2: crash the gateway and restart it with the same spool while the
    # fleet server is still down; its startup line reports the capped count.
    kill -9 "$gateway1_pid" 2>/dev/null || true
    wait "$gateway1_pid" 2>/dev/null || true
    start gateway2 bench/gateway.json5 "$bin_dir/edge-gateway" --spool "$spool" "$@"
    gateway2_pid=$!

    deadline=$((SECONDS + 15))
    startup_line=""
    while ((SECONDS < deadline)); do
        require_alive "$gateway2_pid" edge-gateway
        startup_line="$( { sed -n '/^Relaying node telemetry/p' "$logs/gateway2.log" || true; } | sed -n '1p' )"
        [[ -n "$startup_line" ]] && break
        sleep 0.1
    done
    [[ -n "$startup_line" ]] || fail "Restarted gateway did not log its startup line for the $name variant"

    startup_rows="$(printf '%s\n' "$startup_line" | sed -nE 's/^Relaying node telemetry through durable spool .* \(max_rows=([0-9]+), pending=([0-9]+)\)$/\1/p')"
    pending="$(printf '%s\n' "$startup_line" | sed -nE 's/^Relaying node telemetry through durable spool .* \(max_rows=([0-9]+), pending=([0-9]+)\)$/\2/p')"
    [[ "$startup_rows" == "$expected_max_rows" ]] ||
        fail "Restarted gateway reports max_rows=${startup_rows:-?} instead of $expected_max_rows for the $name variant"
    [[ -n "$pending" ]] || fail "Restarted gateway startup line has no pending count: $startup_line"
    ((pending <= expected_pending)) ||
        fail "Restarted gateway reports pending=$pending, above the $name cap of $expected_pending records"
    ((pending == expected_pending)) ||
        fail "Restarted gateway reports pending=$pending, expected $expected_pending for the $name variant"

    bytes_restart="$(spool_bytes "$spool")"
    ((bytes_restart <= spool_bound)) ||
        fail "Spool files for the $name variant are $bytes_restart bytes after the restart, above the $spool_bound-byte bound"

    # Phase 3: restore the fleet server with the same database and wait for the
    # retained rows to replay once.
    start server2 bench/client.json5 "$bin_dir/fleet-server" --db "$db" 127.0.0.1:0
    server2_pid=$!

    addr2=""
    deadline=$((SECONDS + 15))
    while ((SECONDS < deadline)); do
        require_alive "$gateway2_pid" edge-gateway
        require_alive "$server2_pid" fleet-server
        addr2="$(server_addr server2)"
        [[ -n "$addr2" ]] && break
        sleep 0.1
    done
    [[ -n "$addr2" ]] || fail "Restarted fleet server did not report a listening address for the $name variant"

    deadline=$((SECONDS + 30))
    drained=0
    count=0
    total_acked=0
    while ((SECONDS < deadline)); do
        require_alive "$gateway2_pid" edge-gateway
        require_alive "$server2_pid" fleet-server
        total_acked="$(acked_records gateway2 | count_lines)"
        if fetch_readings "$addr2" 2>/dev/null; then
            count="$(body_record_matches | count_lines)"
            if ((count == expected_pending)) && ((total_acked == expected_pending)) && is_live; then
                drained=1
                break
            fi
        fi
        sleep 0.1
    done
    ((drained)) ||
        fail "Timed out waiting for the $name replay (readings=$count acked=$total_acked expected=$expected_pending)"

    if ! fetch_readings "$addr2" 2>/dev/null; then
        fail "Final GET /readings failed for the $name variant"
    fi
    is_live || fail "Final /readings response is not live for the $name variant"

    duplicate_rows="$(body_record_matches | sort | uniq -d | count_lines)"
    ((duplicate_rows == 0)) ||
        fail "Duplicate records in /readings for the $name variant: $duplicate_rows duplicate rows"

    readings_count="$(body_record_matches | count_lines)"
    ((readings_count == expected_pending)) ||
        fail "/readings has $readings_count records for the $name variant, expected $expected_pending"

    body_record_matches | sed 's/^"record"://' > "$logs/$name-readings.records"
    sed -n "$((evicted_count + 1)),\$p" "$logs/$name-spooled.ids" > "$logs/$name-expected.ids"
    expected_count="$(count_lines < "$logs/$name-expected.ids")"
    ((expected_count == expected_pending)) ||
        fail "Expected $expected_pending newest Spooled records for the $name variant, found $expected_count"

    records_to_json_arrays < "$logs/$name-evicted.ids" | sort > "$logs/$name-evicted.arrays"
    sort "$logs/$name-readings.records" > "$logs/$name-readings.sorted"
    present_evicted="$(comm -12 "$logs/$name-evicted.arrays" "$logs/$name-readings.sorted")"
    [[ -z "$present_evicted" ]] ||
        fail "Evicted record present in /readings for the $name variant: $present_evicted"

    records_to_json_arrays < "$logs/$name-expected.ids" > "$logs/$name-expected.arrays"
    sort "$logs/$name-expected.arrays" > "$logs/$name-expected.sorted"
    sort "$logs/$name-expected.ids" > "$logs/$name-expected-hex.sorted"
    missing_from_readings="$(comm -23 "$logs/$name-expected.sorted" "$logs/$name-readings.sorted")"
    [[ -z "$missing_from_readings" ]] ||
        fail "Newest capped records missing from /readings for the $name variant: $missing_from_readings"
    unexpected_readings="$(comm -13 "$logs/$name-expected.sorted" "$logs/$name-readings.sorted")"
    [[ -z "$unexpected_readings" ]] ||
        fail "/readings has records that were not retained for the $name variant: $unexpected_readings"
    if ! cmp -s "$logs/$name-readings.records" "$logs/$name-expected.arrays"; then
        fail "/readings order differs from the oldest-first replay order for the $name variant"
    fi

    acked_records gateway2 | sort | uniq > "$logs/$name-acked.sorted"
    missing_acks="$(comm -23 "$logs/$name-expected-hex.sorted" "$logs/$name-acked.sorted")"
    [[ -z "$missing_acks" ]] ||
        fail "Retained records without an Acked line for the $name variant: $missing_acks"
    extra_acks="$(comm -13 "$logs/$name-expected-hex.sorted" "$logs/$name-acked.sorted")"
    [[ -z "$extra_acks" ]] ||
        fail "Acked records that were not retained for the $name variant: $extra_acks"

    committed_records new server1 server2 | sort | uniq > "$logs/$name-server.new"
    missing_new="$(comm -23 "$logs/$name-expected-hex.sorted" "$logs/$name-server.new")"
    [[ -z "$missing_new" ]] ||
        fail "Server log has no outcome=new line for retained records in the $name variant: $missing_new"
    duplicate_outcomes="$(committed_records duplicate server1 server2 | count_lines)"
    ((duplicate_outcomes == 0)) ||
        fail "Server log reports $duplicate_outcomes outcome=duplicate lines for the $name variant; replay duplicated records"

    bytes_final="$(spool_bytes "$spool")"
    ((bytes_final <= spool_bound)) ||
        fail "Spool files for the $name variant are $bytes_final bytes after the replay, above the $spool_bound-byte bound"

    kill "$gateway2_pid" "$server2_pid" 2>/dev/null || true
    wait "$gateway2_pid" "$server2_pid" 2>/dev/null || true
    sleep 0.1

    result_pending=$pending
    result_spooled=$spooled_count
    result_evicted=$evicted_count
    if ((bytes_restart > bytes_final)); then
        result_bytes=$bytes_restart
    else
        result_bytes=$bytes_final
    fi
}

run_variant byte "$byte_cap_records" "spool max_bytes=$byte_max_bytes" \
    "$byte_spool_target" "$default_max_rows" --spool-max-bytes "$byte_max_bytes"
byte_pending=$result_pending
byte_spooled=$result_spooled
byte_evicted=$result_evicted
byte_bytes=$result_bytes

run_variant row "$row_max_rows" "spool max_rows=$row_max_rows" \
    "$row_spool_target" "$row_max_rows" --spool-max-rows "$row_max_rows"
row_pending=$result_pending
row_spooled=$result_spooled
row_evicted=$result_evicted
row_bytes=$result_bytes

echo "Capacity bench passed: byte cap kept $byte_pending of $byte_spooled records ($byte_evicted evicted, spool $byte_bytes bytes), row cap kept $row_pending of $row_spooled records ($row_evicted evicted, spool $row_bytes bytes), 0 duplicates"
