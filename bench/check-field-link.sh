#!/usr/bin/env bash
# Verifies the UART field-link bench path over two FIFOs: the fixture node's
# telemetry reaches /readings live, a POST /config yields the exact CONFIG
# line and the fixture's APPLIED line is reported by /config, closing the
# writer makes /readings stale while the gateway stays up and the spool does
# not change, reopening resumes live, and an uplink outage with the field link
# up spools and replays records exactly once with zero duplicates.
set -euo pipefail
export LC_ALL=C

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
source bench/lib.sh
cargo build --locked --bins
bin_dir="${CARGO_TARGET_DIR:-target}/debug"
setup_logs
BENCH_LOGS=(gateway server server2 field-reader)
bench_exit_context="during the field-link check"

node_hex="02020202020202020202020202020202"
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

# True when the captured /readings headers report stale telemetry.
is_stale() {
    grep -qiE '^x-telemetry-status:[[:space:]]*stale' "$logs/readings.headers"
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

# Total bytes of the spool database and any SQLite sidecars.
spool_bytes() {
    local total=0 file size
    for file in "$logs/spool.db" "$logs/spool.db-wal" "$logs/spool.db-shm"; do
        [[ -e "$file" ]] || continue
        size="$(wc -c < "$file" | tr -d ' ')"
        total=$((total + size))
    done
    printf '%d\n' "$total"
}

in_fifo="$logs/field-in.fifo"
out_fifo="$logs/field-out.fifo"
config_lines="$logs/config-lines.txt"
mkfifo "$in_fifo" "$out_fifo"
: > "$config_lines"

# Fixture node output reader: keeps the gateway's output FIFO open and records
# every line verbatim (including its trailing CR).
(
    while IFS= read -r line <&3; do
        printf '%s\n' "$line" >> "$config_lines"
    done
) 3<"$out_fifo" &
pids+=("$!")

start gateway bench/gateway.json5 "$bin_dir/edge-gateway" \
    --spool "$logs/spool.db" \
    --field-link "$in_fifo" --field-link-out "$out_fifo"
gateway_pid=$!
start server bench/client.json5 "$bin_dir/fleet-server" --db "$logs/fleet.db" 127.0.0.1:0
server1_pid=$!

addr1=""
deadline=$((SECONDS + 15))
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$server1_pid" fleet-server
    addr1="$(server_addr server)"
    if [[ -n "$addr1" ]] && grep -Fq 'Relaying node telemetry' "$logs/gateway.log"; then
        break
    fi
    sleep 0.1
done
[[ -n "$addr1" ]] || fail "Fleet server did not report a listening address"
grep -Fq 'Relaying node telemetry' "$logs/gateway.log" || fail "Gateway did not log its startup line"

# Fixture node writer: opening the input FIFO completes the gateway's read
# open; closing this descriptor later is the field-link loss.
exec 4>"$in_fifo"
deadline=$((SECONDS + 10))
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    if grep -Fq "Field link open $in_fifo" "$logs/gateway.log" &&
        grep -Fq "Field link open $out_fifo" "$logs/gateway.log"; then
        break
    fi
    sleep 0.1
done
grep -Fq "Field link open $in_fifo" "$logs/gateway.log" ||
    fail "Gateway did not open the field-link input FIFO $in_fifo"
grep -Fq "Field link open $out_fifo" "$logs/gateway.log" ||
    fail "Gateway did not open the field-link output FIFO $out_fifo"

# Phase 1: the fixture node sends three telemetry lines through the field link.
for n in 1 2 3; do
    printf 'TELEMETRY 0100%s%032x9c31\r\n' "$node_hex" "$n" >&4
done

deadline=$((SECONDS + 20))
live=0
count=0
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$server1_pid" fleet-server
    if fetch_readings "$addr1" 2>/dev/null; then
        count="$(body_record_matches | count_lines)"
        if ((count == 3)) && is_live; then
            live=1
            break
        fi
    fi
    sleep 0.1
done
((live)) || fail "Timed out waiting for 3 live readings over the field link (saw $count)"
for n in 1 2 3; do
    expected_record="$(record_json "$(printf '%032x' "$n")")"
    if ! grep -Fq "\"record\":$expected_record" "$logs/readings.body"; then
        fail "Live /readings response is missing field-link record $expected_record"
    fi
done

# Config round trip: POST /config yields the exact CONFIG line on the output
# FIFO and the fixture's APPLIED line makes GET /config report the config.
node='[2,2,2,2,2,2,2,2,2,2,2,2,2,2,2,2]'
status="$(curl --noproxy '*' --silent --output /dev/null --write-out '%{http_code}' --max-time 2 \
    -H 'Content-Type: application/json' \
    --data "{\"node\":$node,\"revision\":1,\"interval_ms\":10}" \
    "http://$addr1/config")"
[[ "$status" == 200 ]] || fail "POST /config returned HTTP $status"

expected_config=$'CONFIG 010102020202020202020202020202020202010a\r'
got_config=""
deadline=$((SECONDS + 10))
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$server1_pid" fleet-server
    if [[ -s "$config_lines" ]]; then
        got_config="$(sed -n '1p' "$config_lines")"
        break
    fi
    sleep 0.05
done
[[ -n "$got_config" ]] || fail "Timed out waiting for a CONFIG line on the field-link output"
if [[ "$got_config" != "$expected_config" ]]; then
    fail "Field-link CONFIG line differs from the expected line: got $(printf '%q' "$got_config")"
fi
config_line_count="$(count_lines < "$config_lines")"
((config_line_count == 1)) || fail "Expected exactly one CONFIG line on the field-link output, got $config_line_count"
grep -Fq "Field link config node=$node_hex revision=1 interval_ms=10" "$logs/gateway.log" ||
    fail "Gateway did not log the field-link config line"

# The fixture node answers with APPLIED derived from the CONFIG payload.
config_hex="${got_config#CONFIG }"
applied_hex="${config_hex:0:2}02${config_hex:4}"
expected_applied=$'APPLIED 010202020202020202020202020202020202010a\r'
if [[ "$applied_hex" != "${expected_applied#APPLIED }" ]]; then
    fail "Derived APPLIED line differs from the expected line: $(printf '%q' "$applied_hex")"
fi
printf 'APPLIED %s\n' "$applied_hex" >&4

needle="\"node\":$node,\"revision\":1,\"interval_ms\":10"
applied=""
deadline=$((SECONDS + 10))
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$server1_pid" fleet-server
    if applied="$(request "http://$addr1/config" 2>/dev/null)" &&
        [[ "$applied" == *"$needle"* ]] &&
        grep -Fq "Applied config from field link node=$node_hex revision=1" "$logs/gateway.log"; then
        break
    fi
    sleep 0.1
done
[[ "$applied" == *"$needle"* ]] || fail "GET /config did not report the fixture's APPLIED line; got: ${applied:-none}"
grep -Fq "Applied config from field link node=$node_hex revision=1" "$logs/gateway.log" ||
    fail "Gateway did not log the applied config from the field link"

# Wait for the three live records to be acknowledged so the spool is idle.
deadline=$((SECONDS + 20))
drained=0
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$server1_pid" fleet-server
    if grep -qE '^Acked node=[0-9a-f]{32} record=[0-9a-f]{32} pending=0$' "$logs/gateway.log" &&
        [[ "$(acked_records gateway | count_lines)" == "3" ]]; then
        drained=1
        break
    fi
    sleep 0.05
done
((drained)) || fail "Timed out waiting for the live field-link records to drain from the spool"

# Phase 2: close the writer. /readings must go stale while the gateway stays
# up and the spool is unchanged.
spooled_before="$(spooled_records gateway | count_lines)"
bytes_before="$(spool_bytes)"
exec 4>&-

deadline=$((SECONDS + 10))
eof_logged=0
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    if grep -Fq "Field link unavailable: $in_fifo: end of file; retrying in 500 ms" "$logs/gateway.log"; then
        eof_logged=1
        break
    fi
    sleep 0.05
done
((eof_logged)) || fail "Gateway did not log the field-link EOF after the fixture closed its writer"

deadline=$((SECONDS + 15))
stale=0
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$server1_pid" fleet-server
    if fetch_readings "$addr1" 2>/dev/null && is_stale; then
        stale=1
        break
    fi
    sleep 0.2
done
((stale)) || fail "Timed out waiting for /readings to report stale after the field link was closed"

require_alive "$gateway_pid" edge-gateway
spooled_during_loss="$(spooled_records gateway | count_lines)"
((spooled_during_loss == spooled_before)) ||
    fail "Spool changed while the field link was down: $spooled_before -> $spooled_during_loss Spooled records"
bytes_after="$(spool_bytes)"
((bytes_after == bytes_before)) ||
    fail "Spool file changed while the field link was down: $bytes_before -> $bytes_after bytes"

# Reopen the writer; the gateway must reopen the input and readings resume live.
exec 4>"$in_fifo"
deadline=$((SECONDS + 10))
reopened=0
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    opens="$( { grep -cF "Field link open $in_fifo" "$logs/gateway.log" || true; } )"
    if ((opens >= 2)); then
        reopened=1
        break
    fi
    sleep 0.05
done
((reopened)) || fail "Gateway did not reopen the field-link input FIFO after the writer returned"

for n in 4 5 6; do
    printf 'TELEMETRY 0100%s%032x9c31\r\n' "$node_hex" "$n" >&4
done

deadline=$((SECONDS + 20))
resumed=0
count=0
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$server1_pid" fleet-server
    if fetch_readings "$addr1" 2>/dev/null; then
        count="$(body_record_matches | count_lines)"
        if ((count == 6)) && is_live; then
            resumed=1
            break
        fi
    fi
    sleep 0.1
done
((resumed)) || fail "Timed out waiting for live readings to resume after reopening the field link (saw $count)"

deadline=$((SECONDS + 20))
drained=0
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$server1_pid" fleet-server
    if [[ "$(acked_records gateway | count_lines)" == "6" ]]; then
        drained=1
        break
    fi
    sleep 0.05
done
((drained)) || fail "Timed out waiting for the resumed records to drain from the spool"

# Phase 3: with the field link up, stop the fleet server and keep writing.
spooled_before_outage="$(spooled_records gateway | count_lines)"
kill -9 "$server1_pid" 2>/dev/null || true
wait "$server1_pid" 2>/dev/null || true

for n in 7 8 9; do
    printf 'TELEMETRY 0100%s%032x9c31\r\n' "$node_hex" "$n" >&4
done

deadline=$((SECONDS + 15))
spooled=0
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    if [[ "$(spooled_records gateway | count_lines)" == "$((spooled_before_outage + 3))" ]] &&
        grep -Fq 'Uplink unavailable for node=' "$logs/gateway.log"; then
        spooled=1
        break
    fi
    sleep 0.1
done
((spooled)) || fail "Timed out waiting for 3 records to spool and an uplink-unavailable log while the fleet server was stopped"

spooled_records gateway | sed -n "$((spooled_before_outage + 1)),\$p" > "$logs/outage.ids"
outage_count="$(count_lines < "$logs/outage.ids")"
((outage_count == 3)) || fail "Expected 3 records in the uplink outage window, found $outage_count"

# Restart the fleet server with the same database; the gateway replays once.
start server2 bench/client.json5 "$bin_dir/fleet-server" --db "$logs/fleet.db" 127.0.0.1:0
server2_pid=$!

deadline=$((SECONDS + 15))
addr2=""
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$server2_pid" fleet-server
    addr2="$(server_addr server2)"
    [[ -n "$addr2" ]] && break
    sleep 0.1
done
[[ -n "$addr2" ]] || fail "Restarted fleet server did not report a listening address"

deadline=$((SECONDS + 30))
caught_up=0
total_spooled=0
count=0
acked_total=0
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$server2_pid" fleet-server
    total_spooled="$(spooled_records gateway | count_lines)"
    if ((total_spooled > window_limit)); then
        fail "Spooled record count $total_spooled exceeds the $window_limit-reading /readings window"
    fi
    if fetch_readings "$addr2" 2>/dev/null; then
        count="$(body_record_matches | count_lines)"
        acked_total="$(acked_records gateway | count_lines)"
        if ((count == total_spooled)) && ((acked_total == total_spooled)) && is_live; then
            caught_up=1
            break
        fi
    fi
    sleep 0.1
done
((caught_up)) ||
    fail "Timed out waiting for the replay after the uplink recovered (readings=$count spooled=$total_spooled acked=$acked_total)"

require_alive "$gateway_pid" edge-gateway

# Final assertions: every fixture record committed exactly once, zero duplicates.
spooled_records gateway > "$logs/spooled.ids"
spooled_count="$(count_lines < "$logs/spooled.ids")"
((spooled_count == 9)) || fail "Expected 9 Spooled records, found $spooled_count"
spooled_dups="$(sort "$logs/spooled.ids" | uniq -d)"
[[ -z "$spooled_dups" ]] || fail "Spooled record IDs are not distinct: $spooled_dups"
sort "$logs/spooled.ids" > "$logs/spooled.sorted"

readings_count="$(body_record_matches | count_lines)"
((readings_count == spooled_count)) ||
    fail "/readings has $readings_count records but the gateway log has $spooled_count Spooled records"
duplicate_rows="$(body_record_matches | sort | uniq -d | count_lines)"
((duplicate_rows == 0)) || fail "Duplicate records in /readings: $duplicate_rows duplicate rows"

body_record_matches | sed 's/^"record"://' | sort > "$logs/readings.records"
records_to_json_arrays < "$logs/spooled.sorted" | sort > "$logs/spooled.arrays"
missing_from_readings="$(comm -23 "$logs/spooled.arrays" "$logs/readings.records")"
[[ -z "$missing_from_readings" ]] || fail "Spooled records missing from /readings: $missing_from_readings"
unexpected_readings="$(comm -13 "$logs/spooled.arrays" "$logs/readings.records")"
[[ -z "$unexpected_readings" ]] || fail "/readings has records that were never spooled: $unexpected_readings"

acked_records gateway | sort | uniq > "$logs/acked.sorted"
missing_acks="$(comm -23 "$logs/spooled.sorted" "$logs/acked.sorted")"
[[ -z "$missing_acks" ]] || fail "Spooled records without an Acked line: $missing_acks"

committed_records new server server2 | sort | uniq > "$logs/server.new"
missing_new="$(comm -23 "$logs/spooled.sorted" "$logs/server.new")"
[[ -z "$missing_new" ]] || fail "Server log has no outcome=new line for spooled records: $missing_new"
duplicate_outcomes="$(committed_records duplicate server server2 | count_lines)"
((duplicate_outcomes == 0)) || fail "Server log reports $duplicate_outcomes outcome=duplicate lines; replay duplicated records"

records_to_json_arrays < "$logs/outage.ids" | sort > "$logs/outage.arrays"
missing_outage="$(comm -23 "$logs/outage.arrays" "$logs/readings.records")"
[[ -z "$missing_outage" ]] || fail "Records spooled during the uplink outage are missing from /readings: $missing_outage"

eof_count="$( { grep -cF "Field link unavailable: $in_fifo: end of file" "$logs/gateway.log" || true; } )"
((eof_count == 1)) || fail "Expected exactly one field-link EOF log line, found $eof_count"

echo "Field-link bench passed: $spooled_count records committed, config revision 1 round-tripped, stale window observed with spool unchanged, $outage_count records spooled during uplink outage, $duplicate_rows duplicates"
