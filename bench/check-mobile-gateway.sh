#!/usr/bin/env bash
# Verifies the mobile gateway end to end: local ingest and plot data, pending
# growth and live readings while the fleet server is down, kill -9 phone
# restart with the same store (pending and history survive), replay once the
# fleet server returns with zero duplicates, and the PWA served at /.
set -euo pipefail
export LC_ALL=C

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
source bench/lib.sh
dist=apps/mobile-ui/dist
if [[ ! -f "$dist/index.html" ]]; then
    echo "Build the mobile UI first: (cd apps/mobile-ui && trunk build --locked)" >&2
    exit 1
fi
cargo build --locked --bins
bin_dir="${CARGO_TARGET_DIR:-target}/debug"
phone_bin="${MOBILE_GATEWAY_BIN:-$bin_dir/mobile-gateway}"
setup_logs
BENCH_LOGS=(gateway server1 phone1 phone2 server2 node)
bench_exit_context="during the mobile gateway check"

min_initial=3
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

# Prints the HTTP address reported in a named mobile gateway log, if any.
phone_addr() {
    sed -n 's/^Mobile gateway HTTP API listening on //p' "$logs/$1.log"
}

# Writes fleet /readings headers and body into the log directory.
fetch_readings() {
    request -D "$logs/readings.headers" -o "$logs/readings.body" "http://$1/readings"
}

# Writes phone /api/readings headers and body into the log directory.
fetch_phone_readings() {
    request -D "$logs/phone-readings.headers" -o "$logs/phone-readings.body" "http://$1/api/readings"
}

# Writes phone /api/status body into the log directory.
fetch_phone_status() {
    request -o "$logs/phone-status.body" "http://$1/api/status"
}

# True when the captured phone /api/readings headers report live local commits.
is_phone_live() {
    grep -qiE '^x-local-status:[[:space:]]*live' "$logs/phone-readings.headers"
}

# Prints the pending count from the captured phone /api/status body.
phone_pending() {
    local body
    body="$(<"$logs/phone-status.body")"
    if [[ "$body" =~ \"pending\":([0-9]+) ]]; then
        printf '%s\n' "${BASH_REMATCH[1]}"
    fi
}

# Prints the uploaded count from the captured phone /api/status body.
phone_uploaded() {
    local body
    body="$(<"$logs/phone-status.body")"
    if [[ "$body" =~ \"uploaded\":([0-9]+) ]]; then
        printf '%s\n' "${BASH_REMATCH[1]}"
    fi
}

# Prints each match of a JSON record field from the given JSON body file.
record_matches() {
    { grep -o '"record":\[[0-9,]*\]' "$1" || true; }
}

# Counts stdin lines with bash so the check needs no wc/awk/python.
count_lines() {
    local n=0 _
    while IFS= read -r _; do
        n=$((n + 1))
    done
    printf '%d\n' "$n"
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

# Converts a 32-hex record ID to the decimal JSON array the HTTP APIs return.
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

start gateway bench/gateway.json5 "$bin_dir/edge-gateway" --spool "$logs/pi.db"
gateway_pid=$!
start server1 bench/client.json5 "$bin_dir/fleet-server" --db "$logs/fleet.db" 127.0.0.1:0
server_pid=$!

addr1=""
deadline=$((SECONDS + 15))
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$server_pid" fleet-server
    addr1="$(server_addr server1)"
    [[ -n "$addr1" ]] && break
    sleep 0.1
done
[[ -n "$addr1" ]] || fail "Fleet server did not report a listening address"
sleep 0.5

start phone1 bench/client.json5 "$phone_bin" --store "$logs/phone.db" --ui-dir "$dist" 127.0.0.1:0
phone_pid=$!
phone1_addr=""
deadline=$((SECONDS + 15))
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$server_pid" fleet-server
    require_alive "$phone_pid" mobile-gateway
    phone1_addr="$(phone_addr phone1)"
    [[ -n "$phone1_addr" ]] && break
    sleep 0.1
done
[[ -n "$phone1_addr" ]] || fail "Mobile gateway did not report a listening address"

start node bench/client.json5 env NIXY_RECORD_PREFIX=0 NIXY_INTERVAL_MS=200 "$bin_dir/node-sim"
node_pid=$!

# Phase 1: wait for at least three live phone readings and pending=0.
deadline=$((SECONDS + 30))
ready=0
count=0
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$server_pid" fleet-server
    require_alive "$phone_pid" mobile-gateway
    require_alive "$node_pid" node-sim
    if fetch_phone_readings "$phone1_addr" 2>/dev/null && is_phone_live; then
        count="$(record_matches "$logs/phone-readings.body" | count_lines)"
        if ((count >= min_initial)) && fetch_phone_status "$phone1_addr" 2>/dev/null; then
            pending="$(phone_pending)"
            if [[ "$pending" == 0 ]]; then
                ready=1
                break
            fi
        fi
    fi
    sleep 0.05
done
((ready)) || fail "Timed out waiting for at least $min_initial live mobile readings with pending=0"

# Wait for an idle phone between records so the server kill does not land
# inside a commit/ack round trip, then take the Spooled baseline n1.
deadline=$((SECONDS + 10))
n1=""
idle_pattern='^Acked node=[0-9a-f]{32} record=[0-9a-f]{32} pending=0$'
while ((SECONDS < deadline)); do
    require_alive "$server_pid" fleet-server
    require_alive "$gateway_pid" edge-gateway
    require_alive "$phone_pid" mobile-gateway
    if grep -qE "$idle_pattern" <<< "$(sed -n '$p' "$logs/phone1.log")"; then
        n1="$(spooled_records phone1 | count_lines)"
        if grep -qE "$idle_pattern" <<< "$(sed -n '$p' "$logs/phone1.log")" &&
            [[ "$(spooled_records phone1 | count_lines)" == "$n1" ]]; then
            break
        fi
        n1=""
    fi
    sleep 0.05
done
[[ -n "$n1" ]] || fail "Mobile gateway did not reach an idle pending=0 state before the outage"

# Phase 2: cut the fleet server while the node keeps publishing. The phone
# must spool at least three more records, report pending >= 3, and keep
# serving a growing local history.
kill -9 "$server_pid" 2>/dev/null || true
wait "$server_pid" 2>/dev/null || true

deadline=$((SECONDS + 20))
outage_ready=0
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$phone_pid" mobile-gateway
    require_alive "$node_pid" node-sim
    now="$(spooled_records phone1 | count_lines)"
    if ((now >= n1 + min_outage)) && fetch_phone_status "$phone1_addr" 2>/dev/null; then
        pending="$(phone_pending)"
        if [[ "$pending" =~ ^[0-9]+$ ]] && ((pending >= min_outage)); then
            outage_ready=1
            break
        fi
    fi
    sleep 0.05
done
((outage_ready)) || fail "Timed out waiting for $min_outage more Spooled records and pending >= $min_outage after the fleet server was killed"

fetch_phone_readings "$phone1_addr" 2>/dev/null || fail "Phone /api/readings failed while the fleet server was down"
down_count="$(record_matches "$logs/phone-readings.body" | count_lines)"
deadline=$((SECONDS + 20))
grew=0
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$phone_pid" mobile-gateway
    require_alive "$node_pid" node-sim
    if fetch_phone_readings "$phone1_addr" 2>/dev/null; then
        now_count="$(record_matches "$logs/phone-readings.body" | count_lines)"
        if ((now_count > down_count)); then
            grew=1
            break
        fi
    fi
    sleep 0.05
done
((grew)) || fail "Phone /api/readings did not keep growing while the fleet server was down"

# Stop the node and wait for the phone log to settle so the pending count and
# pre-kill history are fixed before the abrupt phone restart.
kill "$node_pid" 2>/dev/null || true
wait "$node_pid" 2>/dev/null || true
wait_log_quiet phone1

deadline=$((SECONDS + 10))
pre_kill_ready=0
while ((SECONDS < deadline)); do
    require_alive "$phone_pid" mobile-gateway
    if fetch_phone_readings "$phone1_addr" 2>/dev/null && fetch_phone_status "$phone1_addr" 2>/dev/null; then
        pending="$(phone_pending)"
        uploaded="$(phone_uploaded)"
        if [[ "$pending" =~ ^[0-9]+$ ]] && [[ "$uploaded" =~ ^[0-9]+$ ]] && ((pending >= min_outage)); then
            pre_kill_ready=1
            break
        fi
    fi
    sleep 0.1
done
((pre_kill_ready)) || fail "Could not read the phone pending count before killing it"
P="$pending"
pre_kill_uploaded="$uploaded"
cp "$logs/phone-readings.body" "$logs/pre-kill.body"

# Phase 3: kill -9 the phone and restart it with the same store while the
# fleet server is still down. The startup line must report pending=P and the
# local history must survive.
kill -9 "$phone_pid" 2>/dev/null || true
wait "$phone_pid" 2>/dev/null || true
sleep 0.5
start phone2 bench/client.json5 "$phone_bin" --store "$logs/phone.db" --ui-dir "$dist" 127.0.0.1:0
phone_pid=$!

phone2_addr=""
startup_line=""
deadline=$((SECONDS + 15))
while ((SECONDS < deadline)); do
    require_alive "$phone_pid" mobile-gateway
    startup_line="$( { sed -n '/^Mobile gateway relaying node telemetry/p' "$logs/phone2.log" || true; } | sed -n '1p')"
    phone2_addr="$(phone_addr phone2)"
    [[ -n "$startup_line" && -n "$phone2_addr" ]] && break
    sleep 0.1
done
[[ -n "$startup_line" ]] || fail "Restarted mobile gateway did not log its startup line"
[[ -n "$phone2_addr" ]] || fail "Restarted mobile gateway did not report a listening address"
startup_pending="$(printf '%s\n' "$startup_line" | sed -nE 's/.*\(pending=([0-9]+), history=([0-9]+), batch_max=[0-9]+\)$/\1/p')"
startup_history="$(printf '%s\n' "$startup_line" | sed -nE 's/.*\(pending=([0-9]+), history=([0-9]+), batch_max=[0-9]+\)$/\2/p')"
[[ -n "$startup_pending" ]] || fail "Restarted mobile gateway startup line has no pending count: $startup_line"
((startup_pending == P)) || fail "Restarted mobile gateway reports pending=$startup_pending; expected $P pending records from the store"
[[ -n "$startup_history" ]] || fail "Restarted mobile gateway startup line has no history count: $startup_line"
((startup_history == pre_kill_uploaded)) || fail "Restarted mobile gateway reports history=$startup_history; expected $pre_kill_uploaded acked rows from the store"

fetch_phone_readings "$phone2_addr" 2>/dev/null || fail "Restarted mobile gateway /api/readings failed"
if ! cmp -s "$logs/pre-kill.body" "$logs/phone-readings.body"; then
    fail "Restarted mobile gateway /api/readings lost or changed the pre-kill history"
fi
fetch_phone_status "$phone2_addr" 2>/dev/null || fail "Restarted mobile gateway /api/status failed"
pending_after_restart="$(phone_pending)"
((pending_after_restart == P)) || fail "Restarted mobile gateway /api/status pending=$pending_after_restart; expected $P"

# Phase 4: restore the fleet server with the same database and wait for the
# phone to drain its pending rows to pending=0.
start server2 bench/client.json5 "$bin_dir/fleet-server" --db "$logs/fleet.db" 127.0.0.1:0
server_pid=$!
addr2=""
deadline=$((SECONDS + 15))
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$phone_pid" mobile-gateway
    require_alive "$server_pid" fleet-server
    addr2="$(server_addr server2)"
    [[ -n "$addr2" ]] && break
    sleep 0.1
done
[[ -n "$addr2" ]] || fail "Restarted fleet server did not report a listening address"

spooled_records phone1 phone2 | sort -u > "$logs/spooled.ids"
spooled_count="$(count_lines < "$logs/spooled.ids")"
if ((spooled_count < min_initial + min_outage)); then
    fail "Expected at least $((min_initial + min_outage)) distinct Spooled records, found $spooled_count"
fi
if ((spooled_count > window_limit)); then
    fail "Spooled record count $spooled_count exceeds the $window_limit-reading /readings window; the mobile gateway check timing changed"
fi

deadline=$((SECONDS + 40))
drained=0
pending=1
readings_now=0
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$phone_pid" mobile-gateway
    require_alive "$server_pid" fleet-server
    acked_records phone1 phone2 | sort -u > "$logs/acked.ids"
    missing_acks="$(comm -23 "$logs/spooled.ids" "$logs/acked.ids")"
    pending_ok=0
    if fetch_phone_status "$phone2_addr" 2>/dev/null; then
        pending="$(phone_pending)"
        if [[ "$pending" =~ ^[0-9]+$ ]]; then
            pending_ok=1
        fi
    fi
    # The last record can be acked between reading the log and asking for the
    # count, so a missing ack only counts if it is still missing at the end.
    if ((pending_ok)) && [[ "$pending" == 0 ]] && [[ -z "$missing_acks" ]] &&
        fetch_readings "$addr2" 2>/dev/null; then
        readings_now="$(record_matches "$logs/readings.body" | count_lines)"
        if ((readings_now > spooled_count)); then
            fail "/readings has $readings_now records but the mobile gateway logs have $spooled_count distinct Spooled records"
        fi
        duplicates_now="$(record_matches "$logs/readings.body" | sort | uniq -d | count_lines)"
        if ((readings_now == spooled_count)) && ((duplicates_now == 0)); then
            drained=1
            break
        fi
    fi
    sleep 0.1
done
((drained)) || fail "Timed out waiting for the phone to drain (pending=$pending, fleet /readings=$readings_now, distinct spooled=$spooled_count, spooled without an Acked line=${missing_acks:-none})"

# Final assertions.
spooled_records phone1 phone2 | sort -u > "$logs/spooled.ids"
spooled_count="$(count_lines < "$logs/spooled.ids")"
if ((spooled_count < min_initial + min_outage)); then
    fail "Expected at least $((min_initial + min_outage)) distinct Spooled records, found $spooled_count"
fi
if ((spooled_count > window_limit)); then
    fail "Spooled record count $spooled_count exceeds the $window_limit-reading /readings window; the mobile gateway check timing changed"
fi
spooled_dups="$(spooled_records phone1 phone2 | sort | uniq -d)"
[[ -z "$spooled_dups" ]] || fail "Spooled record IDs are not distinct: $spooled_dups"

fetch_readings "$addr2" || fail "Final GET /readings failed"
record_matches "$logs/readings.body" > "$logs/readings.records.raw"
readings_count="$(count_lines < "$logs/readings.records.raw")"
if ((readings_count != spooled_count)); then
    fail "/readings has $readings_count records but the mobile gateway logs have $spooled_count distinct Spooled records"
fi
duplicate_rows="$(sort "$logs/readings.records.raw" | uniq -d | count_lines)"
((duplicate_rows == 0)) || fail "Duplicate records in /readings: $duplicate_rows duplicate rows"
sed 's/^"record"://' "$logs/readings.records.raw" | sort > "$logs/readings.records"
records_to_json_arrays < "$logs/spooled.ids" | sort > "$logs/spooled.arrays"
missing_from_readings="$(comm -23 "$logs/spooled.arrays" "$logs/readings.records")"
[[ -z "$missing_from_readings" ]] || fail "Spooled records missing from /readings: $missing_from_readings"
unexpected_readings="$(comm -13 "$logs/spooled.arrays" "$logs/readings.records")"
[[ -z "$unexpected_readings" ]] || fail "/readings has records that were never spooled: $unexpected_readings"

acked_records phone1 phone2 | sort -u > "$logs/acked.ids"
missing_acks="$(comm -23 "$logs/spooled.ids" "$logs/acked.ids")"
[[ -z "$missing_acks" ]] || fail "Spooled records without an Acked line: $missing_acks"
extra_acks="$(comm -13 "$logs/spooled.ids" "$logs/acked.ids")"
[[ -z "$extra_acks" ]] || fail "Acked records that were never spooled: $extra_acks"

fetch_phone_status "$phone2_addr" || fail "Final GET /api/status failed"
[[ "$(phone_pending)" == 0 ]] || fail "Phone /api/status pending=$(phone_pending); expected pending=0"

fetch_phone_readings "$phone2_addr" || fail "Final GET /api/readings failed"
record_matches "$logs/phone-readings.body" > "$logs/phone-readings.records.raw"
phone_count="$(count_lines < "$logs/phone-readings.records.raw")"
if ((phone_count != spooled_count)); then
    fail "Phone /api/readings has $phone_count records; expected $spooled_count distinct Spooled records"
fi
phone_duplicate_rows="$(sort "$logs/phone-readings.records.raw" | uniq -d | count_lines)"
((phone_duplicate_rows == 0)) || fail "Duplicate records in phone /api/readings: $phone_duplicate_rows duplicate rows"
sed 's/^"record"://' "$logs/phone-readings.records.raw" | sort > "$logs/phone-readings.records"
missing_phone="$(comm -23 "$logs/spooled.arrays" "$logs/phone-readings.records")"
[[ -z "$missing_phone" ]] || fail "Spooled records missing from phone /api/readings: $missing_phone"
unexpected_phone="$(comm -13 "$logs/spooled.arrays" "$logs/phone-readings.records")"
[[ -z "$unexpected_phone" ]] || fail "Phone /api/readings has records that were never spooled: $unexpected_phone"

if ! page="$(request "http://$phone2_addr/" 2>/dev/null)" ||
    [[ "$page" != *"<title>Nixy Mobile Gateway</title>"* ]]; then
    fail "Mobile PWA HTML with <title>Nixy Mobile Gateway</title> is not served at the mobile gateway root"
fi

outage_count="$( { spooled_records phone1 | sed -n "$((n1 + 1)),\$p"; } | count_lines )"
((outage_count >= min_outage)) || fail "Expected at least $min_outage records spooled during the outage, found $outage_count"

echo "Mobile gateway bench passed: $spooled_count records committed, $outage_count spooled during outage, $P pending across kill -9 restart, 0 duplicates"
