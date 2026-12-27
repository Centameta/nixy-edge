#!/usr/bin/env bash
# Verifies 16-record batch retry across a fleet-server outage: the gateway
# spools at least 20 records with --spool-batch-max 16 while the fleet server
# is stopped, then the server restarts with --drop-first-ack so the first
# multi-record batch is committed and its ack dropped. The gateway must retry
# the faulted batch, the server must report duplicate outcomes only for the
# faulted batch's records, every spooled record must reach /readings exactly
# once, and the gateway log must show Batch query/Batch ack lines with
# records >= 2.
set -euo pipefail
export LC_ALL=C

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
source bench/lib.sh
cargo build --locked --bins
bin_dir="${CARGO_TARGET_DIR:-target}/debug"
setup_logs
BENCH_LOGS=(gateway server node)
bench_exit_context="during the batch check"

batch_max=16
min_spooled=20
window_limit=128
node_interval_ms=150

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

spooled_nodes() {
    sed -nE 's/^Spooled node=([0-9a-f]{32}) record=[0-9a-f]{32}$/\1/p' "$logs/gateway.log" | sort -u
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

# Phase 1: start the gateway with batching enabled while the fleet server is
# still stopped.
start gateway bench/gateway.json5 "$bin_dir/edge-gateway" --spool "$logs/spool.db" --spool-batch-max "$batch_max"
gateway_pid=$!

deadline=$((SECONDS + 15))
gateway_ready=0
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    if grep -Fq 'Relaying node telemetry' "$logs/gateway.log"; then
        gateway_ready=1
        break
    fi
    sleep 0.1
done
((gateway_ready)) || fail "Gateway did not log its startup line"

start node bench/client.json5 env NIXY_RECORD_PREFIX=0 NIXY_INTERVAL_MS="$node_interval_ms" "$bin_dir/node-sim"
node_pid=$!

# Keep the fleet server stopped until at least 20 records spool.
deadline=$((SECONDS + 30))
spooled_now=0
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$node_pid" node-sim
    spooled_now="$(spooled_records gateway | count_lines)"
    if ((spooled_now >= min_spooled)); then
        break
    fi
    sleep 0.05
done
((spooled_now >= min_spooled)) ||
    fail "Timed out waiting for $min_spooled Spooled records while the fleet server was stopped (saw $spooled_now)"

# Stop the node so the spooled record set is fixed before the replay.
kill "$node_pid" 2>/dev/null || true
wait "$node_pid" 2>/dev/null || true
sleep 0.3
require_alive "$gateway_pid" edge-gateway

# Phase 2: start the fleet server with --drop-first-ack so the first batch is
# committed and its ack reply is dropped.
start server bench/client.json5 "$bin_dir/fleet-server" --db "$logs/fleet.db" --drop-first-ack 127.0.0.1:0
server_pid=$!

deadline=$((SECONDS + 15))
addr=""
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$server_pid" fleet-server
    addr="$(server_addr server)"
    [[ -n "$addr" ]] && break
    sleep 0.1
done
[[ -n "$addr" ]] || fail "Fleet server did not report a listening address"

# Phase 3: wait for the faulted batch and the remaining records to drain.
deadline=$((SECONDS + 30))
drained=0
spooled_count=0
acked_total=0
count=0
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$server_pid" fleet-server
    spooled_count="$(spooled_records gateway | count_lines)"
    if ((spooled_count > window_limit)); then
        fail "Spooled record count $spooled_count exceeds the $window_limit-reading /readings window; the batch check timing changed"
    fi
    acked_total="$(acked_records gateway | count_lines)"
    if fetch_readings "$addr" 2>/dev/null; then
        count="$(body_record_matches | count_lines)"
        if ((count == spooled_count)) && ((acked_total == spooled_count)) && is_live &&
            grep -qE '^Batch ack node=[0-9a-f]{32} records=[0-9]+ pending=0$' "$logs/gateway.log"; then
            drained=1
            break
        fi
    fi
    sleep 0.1
done
((drained)) || fail "Timed out waiting for the batch replay to drain (readings=$count spooled=$spooled_count acked=$acked_total)"

if ! fetch_readings "$addr" 2>/dev/null; then
    fail "Final GET /readings failed"
fi
is_live || fail "Final /readings response is not live"

# Assertions.
spooled_records gateway > "$logs/spooled.ids"
spooled_count="$(count_lines < "$logs/spooled.ids")"
((spooled_count >= min_spooled)) ||
    fail "Expected at least $min_spooled Spooled records, found $spooled_count"
((spooled_count <= window_limit)) ||
    fail "Spooled record count $spooled_count exceeds the $window_limit-reading /readings window; the batch check timing changed"
spooled_dups="$(sort "$logs/spooled.ids" | uniq -d)"
[[ -z "$spooled_dups" ]] || fail "Spooled record IDs are not distinct: $spooled_dups"
sort "$logs/spooled.ids" > "$logs/spooled.sorted"

spooled_nodes > "$logs/spooled.nodes"
spooled_node_count="$(count_lines < "$logs/spooled.nodes")"
((spooled_node_count == 1)) || fail "Spooled records name $spooled_node_count nodes; expected one"
spooled_node="$(sed -n '1p' "$logs/spooled.nodes")"

readings_count="$(body_record_matches | count_lines)"
duplicate_rows="$(body_record_matches | sort | uniq -d | count_lines)"
((duplicate_rows == 0)) || fail "Duplicate records in /readings: $duplicate_rows duplicate rows"

body_record_matches | sed 's/^"record"://' | sort > "$logs/readings.records"
records_to_json_arrays < "$logs/spooled.sorted" | sort > "$logs/spooled.arrays"
missing_from_readings="$(comm -23 "$logs/spooled.arrays" "$logs/readings.records")"
[[ -z "$missing_from_readings" ]] || fail "Spooled records missing from /readings: $missing_from_readings"
unexpected_readings="$(comm -13 "$logs/spooled.arrays" "$logs/readings.records")"
[[ -z "$unexpected_readings" ]] || fail "/readings has records that were never spooled: $unexpected_readings"
((readings_count == spooled_count)) ||
    fail "/readings has $readings_count records but the gateway log has $spooled_count Spooled records"

acked_records gateway | sort > "$logs/acked.sorted"
missing_acks="$(comm -23 "$logs/spooled.sorted" "$logs/acked.sorted")"
[[ -z "$missing_acks" ]] || fail "Spooled records without an Acked line: $missing_acks"
extra_acks="$(comm -13 "$logs/spooled.sorted" "$logs/acked.sorted")"
[[ -z "$extra_acks" ]] || fail "Acked records that were never spooled: $extra_acks"
acked_count="$(count_lines < "$logs/acked.sorted")"
((acked_count == spooled_count)) ||
    fail "Expected $spooled_count Acked lines (one per spooled record), found $acked_count"

committed_records new server > "$logs/server.new.ordered"
sort "$logs/server.new.ordered" > "$logs/server.new"
missing_new="$(comm -23 "$logs/spooled.sorted" "$logs/server.new")"
[[ -z "$missing_new" ]] || fail "Server log has no outcome=new line for spooled records: $missing_new"
extra_new="$(comm -13 "$logs/spooled.sorted" "$logs/server.new")"
[[ -z "$extra_new" ]] || fail "Server log has outcome=new lines for records that were never spooled: $extra_new"
new_dups="$(uniq -d "$logs/server.new")"
[[ -z "$new_dups" ]] || fail "Server log has more than one outcome=new line for records: $new_dups"

fault_lines="$(sed -nE '/^Bench fault: dropped ack /p' "$logs/server.log" | count_lines)"
((fault_lines == 1)) ||
    fail "Expected exactly one 'Bench fault: dropped ack' line in the server log, found $fault_lines"
fault_single="$(sed -nE 's/^Bench fault: dropped ack node=[0-9a-f]{32} record=([0-9a-f]{32})$/\1/p' "$logs/server.log")"
[[ -z "$fault_single" ]] ||
    fail "Server log has a single-record 'Bench fault: dropped ack' line; expected a multi-record batch fault: $fault_single"
sed -nE 's/^Bench fault: dropped ack node=([0-9a-f]{32}) records=([0-9]+)$/\1 \2/p' "$logs/server.log" > "$logs/fault.batch"
fault_batch_count="$(count_lines < "$logs/fault.batch")"
((fault_batch_count == 1)) ||
    fail "Expected exactly one multi-record 'Bench fault: dropped ack ... records=<k>' line in the server log, found $fault_batch_count"
read -r fault_node fault_records < "$logs/fault.batch"
((fault_records >= 2)) || fail "Faulted batch has records=$fault_records; expected at least 2"
((fault_records == batch_max)) ||
    fail "Faulted batch has records=$fault_records; expected a full $batch_max-record batch"
[[ "$fault_node" == "$spooled_node" ]] ||
    fail "Faulted batch node=$fault_node does not match the spooled node $spooled_node"

sed -nE 's/^Batch query node=([0-9a-f]{32}) records=([0-9]+)$/\1 \2/p' "$logs/gateway.log" > "$logs/batch.queries"
batch_query_count=0
batch_query_max=0
fault_query_count=0
while read -r node records; do
    batch_query_count=$((batch_query_count + 1))
    if ((records > batch_query_max)); then
        batch_query_max=$records
    fi
    [[ "$node" == "$spooled_node" ]] ||
        fail "Batch query node=$node does not match the spooled node $spooled_node"
    if ((records < 1 || records > batch_max)); then
        fail "Batch query has records=$records outside 1..=$batch_max"
    fi
    if [[ "$node" == "$fault_node" ]] && ((records == fault_records)); then
        fault_query_count=$((fault_query_count + 1))
    fi
done < "$logs/batch.queries"
((batch_query_count > 0)) || fail "Gateway log has no 'Batch query' line"
((batch_query_max >= 2)) ||
    fail "Gateway log has no 'Batch query' line with records >= 2 (max records=$batch_query_max)"
((fault_query_count >= 2)) ||
    fail "Gateway log shows $fault_query_count 'Batch query' lines for the faulted $fault_records-record batch; expected at least 2 (original and retry)"

sed -nE 's/^Batch ack node=([0-9a-f]{32}) records=([0-9]+) pending=([0-9]+)$/\1 \2 \3/p' "$logs/gateway.log" > "$logs/batch.acks"
batch_ack_count=0
batch_ack_max=0
batch_ack_records_sum=0
fault_ack_count=0
pending_expected="$spooled_count"
while read -r node records pending; do
    batch_ack_count=$((batch_ack_count + 1))
    if ((records > batch_ack_max)); then
        batch_ack_max=$records
    fi
    [[ "$node" == "$spooled_node" ]] ||
        fail "Batch ack node=$node does not match the spooled node $spooled_node"
    if ((records < 1 || records > batch_max)); then
        fail "Batch ack has records=$records outside 1..=$batch_max"
    fi
    batch_ack_records_sum=$((batch_ack_records_sum + records))
    pending_expected=$((pending_expected - records))
    ((pending == pending_expected)) ||
        fail "Batch ack pending=$pending does not match the expected $pending_expected remaining after $batch_ack_records_sum records"
    if [[ "$node" == "$fault_node" ]] && ((records == fault_records)); then
        fault_ack_count=$((fault_ack_count + 1))
    fi
done < "$logs/batch.acks"
((batch_ack_count > 0)) || fail "Gateway log has no 'Batch ack' line"
((batch_ack_max >= 2)) ||
    fail "Gateway log has no 'Batch ack' line with records >= 2 (max records=$batch_ack_max)"
((fault_ack_count >= 1)) ||
    fail "Gateway log has no 'Batch ack' line for the faulted $fault_records-record batch"
((batch_ack_records_sum == spooled_count)) ||
    fail "Batch ack lines deleted $batch_ack_records_sum records but $spooled_count were spooled"
((pending_expected == 0)) || fail "Batch ack lines end with pending=$pending_expected; expected 0"

committed_records duplicate server > "$logs/server.duplicate.ordered"
sort "$logs/server.duplicate.ordered" > "$logs/server.duplicate"
duplicate_count="$(count_lines < "$logs/server.duplicate")"
((duplicate_count > 0)) ||
    fail "Server log has no outcome=duplicate line; the faulted batch was not retried"
duplicate_dups="$(uniq -d "$logs/server.duplicate")"
[[ -z "$duplicate_dups" ]] || fail "Server log has more than one outcome=duplicate line for records: $duplicate_dups"

# The faulted batch is the first fault_records records the server committed
# as new before dropping the ack for its first query.
sed -n "1,${fault_records}p" "$logs/server.new.ordered" | sort > "$logs/faulted.sorted"
faulted_count="$(count_lines < "$logs/faulted.sorted")"
((faulted_count == fault_records)) ||
    fail "Server log has $faulted_count outcome=new lines before the faulted batch; expected $fault_records"
faulted_dups="$(uniq -d "$logs/faulted.sorted")"
[[ -z "$faulted_dups" ]] || fail "Faulted batch record IDs are not distinct: $faulted_dups"
missing_duplicates="$(comm -23 "$logs/faulted.sorted" "$logs/server.duplicate")"
[[ -z "$missing_duplicates" ]] ||
    fail "Faulted batch records without an outcome=duplicate retry line: $missing_duplicates"
other_duplicates="$(comm -13 "$logs/faulted.sorted" "$logs/server.duplicate")"
[[ -z "$other_duplicates" ]] ||
    fail "Server log reports outcome=duplicate outside the faulted batch: $other_duplicates"
((duplicate_count == fault_records)) ||
    fail "Server log has $duplicate_count outcome=duplicate lines; expected $fault_records for the faulted batch"

echo "Batch bench passed: $spooled_count records committed, $fault_records-record batch faulted and retried ($duplicate_count duplicate outcomes), $batch_ack_count batch acks, 0 duplicates"
