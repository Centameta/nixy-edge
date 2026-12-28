#!/usr/bin/env bash
# Verifies record identity and durability across restarts. A node-sim restarted
# with the same NIXY_RECORD_PREFIX=0 re-emits record IDs that were already
# committed, so the fleet server must acknowledge duplicate outcomes, add no
# rows, and keep the stored values. A restart with a fresh prefix must add new
# records. Finally, killing and restarting the gateway, fleet server, and node
# with the same spool and database must preserve committed rows, replay the
# records spooled during the outage exactly once, and serve new records live.
set -euo pipefail
export LC_ALL=C

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
source bench/lib.sh
cargo build --locked --bins
bin_dir="${CARGO_TARGET_DIR:-target}/debug"
setup_logs
BENCH_LOGS=(gateway1 gateway2 server1 server2 node1 node2 node3 node4 node5)
bench_exit_context="during the restart check"

node_interval_ms=150
baseline_min=12
min_duplicates=3
min_fresh=2
min_pending=3
min_live=2
window_limit=128
prefix_reused=0
prefix_fresh=1
prefix_pending=2
prefix_live=3
fresh_hex=0000000000000001
pending_hex=0000000000000002
live_hex=0000000000000003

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

# Prints the captured record+value pairs, one per row, in /readings order.
body_value_matches() {
    { grep -o '"record":\[[0-9,]*\],"temperature_centi_c":[-0-9]*' "$logs/readings.body" || true; }
}

# Writes the captured record+value pairs into the given file.
save_values() {
    body_value_matches > "$1"
}

# Prints the recorded temperature for a JSON record array in a values file.
value_for() {
    local file="$1" array="$2" line
    line="$( { grep -F "\"record\":${array}," "$file" || true; } | sed -n '1p')"
    printf '%s\n' "${line##*:}"
}

# Prints the record arrays from the captured /readings body, sorted.
readings_records() {
    body_record_matches | sed 's/^"record"://' | sort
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

# Converts hex record IDs read from stdin to JSON arrays, one per line.
records_to_json_arrays() {
    local id
    while IFS= read -r id; do
        record_json "$id"
        printf '\n'
    done
}

# Verifies a record ID appears in the given values file with the temperature
# node-sim derives from its per-boot sequence.
verify_record_value() {
    local file="$1" hex="$2" sequence expected array actual
    sequence="$((16#${hex:16:16}))"
    expected=$((2000 + sequence % 100))
    array="$(record_json "$hex")"
    actual="$(value_for "$file" "$array")"
    if [[ -z "$actual" ]]; then
        fail "Record $hex is missing from /readings"
    fi
    if [[ "$actual" != "$expected" ]]; then
        fail "Record $hex has temperature $actual; expected $expected"
    fi
}

# True when the captured /readings body is live with as many rows as distinct
# Spooled records, the last line of the named gateway log reports pending=0,
# and Spooled and Acked line counts match across the given gateway logs. When
# expected is non-zero, the /readings row count must equal it.
drained_state() {
    local expected="$1" gateway_log="$2"
    shift 2
    local spooled_total spooled_unique acked_total count unique_count last_line
    spooled_total="$(spooled_records "$@" | count_lines)"
    spooled_unique="$(spooled_records "$@" | sort -u | count_lines)"
    acked_total="$(acked_records "$@" | count_lines)"
    count="$(body_record_matches | count_lines)"
    unique_count="$(body_record_matches | sort -u | count_lines)"
    last_line="$(sed -n '$p' "$logs/$gateway_log.log")"
    if ((acked_total != spooled_total)); then
        return 1
    fi
    if ((unique_count != spooled_unique)); then
        return 1
    fi
    if ((expected > 0 && count != expected)); then
        return 1
    fi
    is_live || return 1
    [[ "$last_line" =~ ^Acked\ node=[0-9a-f]{32}\ record=[0-9a-f]{32}\ pending=0$ ]]
}

# Waits until the bench is drained and quiet: a confirmation poll 0.2 s later
# must still satisfy drained_state. Sets drained_count to the /readings count.
wait_drained() {
    local addr="$1" expected="$2" gateway_log="$3"
    shift 3
    local deadline=$((SECONDS + 30))
    while ((SECONDS < deadline)); do
        require_alive "$gateway_pid" edge-gateway
        require_alive "$server_pid" fleet-server
        if fetch_readings "$addr" 2>/dev/null && drained_state "$expected" "$gateway_log" "$@"; then
            sleep 0.2
            if fetch_readings "$addr" 2>/dev/null && drained_state "$expected" "$gateway_log" "$@"; then
                drained_count="$(body_record_matches | count_lines)"
                return 0
            fi
        fi
        sleep 0.1
    done
    fail "Timed out waiting for the spool to drain (readings=$(body_record_matches | count_lines) expected=$expected)"
}

# Waits until the restarted gateway has acknowledged all pending records to
# the restarted fleet server and /readings reports live.
wait_replayed() {
    local addr="$1" pending="$2" deadline=$((SECONDS + 30))
    local new_lines acked_lines last_line
    while ((SECONDS < deadline)); do
        require_alive "$gateway_pid" edge-gateway
        require_alive "$server_pid" fleet-server
        new_lines="$(committed_records new server2 | count_lines)"
        acked_lines="$(acked_records gateway2 | count_lines)"
        last_line="$(sed -n '$p' "$logs/gateway2.log")"
        if fetch_readings "$addr" 2>/dev/null &&
            ((new_lines == pending)) && ((acked_lines == pending)) && is_live &&
            [[ "$last_line" =~ ^Acked\ node=[0-9a-f]{32}\ record=[0-9a-f]{32}\ pending=0$ ]]; then
            return 0
        fi
        sleep 0.1
    done
    fail "Timed out waiting for $pending pending records to replay (server outcome=new=$new_lines, gateway Acked=$acked_lines)"
}

# Phase 1: baseline run with a pinned record prefix. Wait for live readings,
# stop the node, and drain so the committed baseline is fixed.
start gateway1 bench/gateway.json5 "$bin_dir/edge-gateway" --spool "$logs/spool.db"
gateway1_pid=$!
start server1 bench/client.json5 "$bin_dir/fleet-server" --db "$logs/fleet.db" 127.0.0.1:0
server1_pid=$!
gateway_pid=$gateway1_pid
server_pid=$server1_pid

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

start node1 bench/client.json5 env NIXY_RECORD_PREFIX="$prefix_reused" NIXY_INTERVAL_MS="$node_interval_ms" "$bin_dir/node-sim"
node_pid=$!
deadline=$((SECONDS + 30))
baseline_ready=0
count=0
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$server_pid" fleet-server
    require_alive "$node_pid" node-sim
    if fetch_readings "$addr1" 2>/dev/null; then
        count="$(body_record_matches | count_lines)"
        if ((count >= baseline_min)) && is_live; then
            baseline_ready=1
            break
        fi
    fi
    sleep 0.05
done
((baseline_ready)) || fail "Timed out waiting for $baseline_min live baseline readings (saw $count)"

kill "$node_pid" 2>/dev/null || true
wait "$node_pid" 2>/dev/null || true
sleep 0.3

wait_drained "$addr1" 0 gateway1 gateway1
n1="$drained_count"
((n1 >= baseline_min)) || fail "Expected at least $baseline_min baseline records, found $n1"
((n1 <= window_limit)) || fail "Baseline record count $n1 exceeds the $window_limit-reading /readings window"

duplicate_rows="$(body_record_matches | sort | uniq -d | count_lines)"
((duplicate_rows == 0)) || fail "Duplicate records in /readings: $duplicate_rows duplicate rows"

save_values "$logs/phase1.values"
cp "$logs/readings.body" "$logs/phase1.body"
spooled_records gateway1 | sort > "$logs/phase1.spooled"
spooled_dups="$(uniq -d "$logs/phase1.spooled")"
[[ -z "$spooled_dups" ]] || fail "Baseline Spooled record IDs are not distinct: $spooled_dups"
cp "$logs/phase1.spooled" "$logs/phase1.ids"
n1_ids="$(count_lines < "$logs/phase1.ids")"
((n1_ids == n1)) || fail "/readings has $n1 records but the gateway log has $n1_ids distinct Spooled records"

committed_records new server1 | sort > "$logs/server1.new"
new_count="$(count_lines < "$logs/server1.new")"
((new_count == n1)) || fail "Server log has $new_count outcome=new lines; expected $n1"
new_dups="$(uniq -d "$logs/server1.new")"
[[ -z "$new_dups" ]] || fail "Server log has more than one outcome=new line for records: $new_dups"
duplicate_outcomes="$(committed_records duplicate server1 | count_lines)"
((duplicate_outcomes == 0)) || fail "Server log reports $duplicate_outcomes outcome=duplicate lines before any restart"
while IFS= read -r id; do
    verify_record_value "$logs/phase1.values" "$id"
done < "$logs/phase1.ids"

# Phase 2: restart node-sim with the same pinned prefix. The sequence starts
# at 1 again, so the node re-emits record IDs that were just committed; stop
# it after a few duplicates, before the sequence can reach an unseen ID.
start node2 bench/client.json5 env NIXY_RECORD_PREFIX="$prefix_reused" NIXY_INTERVAL_MS="$node_interval_ms" "$bin_dir/node-sim"
node_pid=$!
deadline=$((SECONDS + 15))
duplicate_outcomes=0
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$server_pid" fleet-server
    require_alive "$node_pid" node-sim
    duplicate_outcomes="$(committed_records duplicate server1 | count_lines)"
    if ((duplicate_outcomes >= min_duplicates)); then
        break
    fi
    sleep 0.05
done
((duplicate_outcomes >= min_duplicates)) ||
    fail "Reused-prefix restart produced $duplicate_outcomes outcome=duplicate lines; expected at least $min_duplicates"
kill "$node_pid" 2>/dev/null || true
wait "$node_pid" 2>/dev/null || true
sleep 0.3

wait_drained "$addr1" 0 gateway1 gateway1
phase2_count="$drained_count"
save_values "$logs/phase2.values"
cp "$logs/readings.body" "$logs/phase2.body"

duplicate_rows="$(body_record_matches | sort | uniq -d | count_lines)"
((duplicate_rows == 0)) ||
    fail "Duplicate records in /readings after the reused-prefix restart: $duplicate_rows duplicate rows"
if ((phase2_count != n1)); then
    fail "Reused-prefix restart added rows: /readings has $phase2_count records, expected $n1"
fi
if ! cmp -s "$logs/phase1.values" "$logs/phase2.values"; then
    fail "Reused-prefix restart changed recorded values: $(diff -u "$logs/phase1.values" "$logs/phase2.values" | sed -n '3,8p' | tr '\n' ' ')"
fi
if ! cmp -s "$logs/phase1.body" "$logs/phase2.body"; then
    fail "Reused-prefix restart changed the /readings rows"
fi

phase2_duplicate_outcomes="$(committed_records duplicate server1 | count_lines)"
((phase2_duplicate_outcomes >= min_duplicates)) ||
    fail "Reused-prefix restart produced $phase2_duplicate_outcomes outcome=duplicate lines; expected at least $min_duplicates"
committed_records duplicate server1 | sort > "$logs/duplicate.ids"
extra_duplicates="$(comm -13 "$logs/phase1.ids" "$logs/duplicate.ids")"
[[ -z "$extra_duplicates" ]] ||
    fail "Duplicate outcomes for records that were not committed before the restart: $extra_duplicates"
committed_records new server1 | sort > "$logs/server1.new"
new_count="$(count_lines < "$logs/server1.new")"
((new_count == n1)) ||
    fail "Reused-prefix restart added rows: server log has $new_count outcome=new lines for $n1 baseline records"
while IFS= read -r id; do
    verify_record_value "$logs/phase2.values" "$id"
done < "$logs/phase1.ids"

# Phase 3: restart node-sim with a fresh prefix. The sequence restarts at 1,
# but the new prefix gives a disjoint ID space so the records are new rows.
start node3 bench/client.json5 env NIXY_RECORD_PREFIX="$prefix_fresh" NIXY_INTERVAL_MS="$node_interval_ms" "$bin_dir/node-sim"
node_pid=$!
deadline=$((SECONDS + 15))
fresh_new=0
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$server_pid" fleet-server
    require_alive "$node_pid" node-sim
    fresh_new="$(committed_records new server1 | grep -c "^${fresh_hex}" || true)"
    if ((fresh_new >= min_fresh)); then
        break
    fi
    sleep 0.05
done
((fresh_new >= min_fresh)) ||
    fail "Fresh-prefix restart added no new records: expected at least $min_fresh outcome=new lines with prefix $prefix_fresh, found $fresh_new"
kill "$node_pid" 2>/dev/null || true
wait "$node_pid" 2>/dev/null || true
sleep 0.3

wait_drained "$addr1" 0 gateway1 gateway1
phase3_count="$drained_count"
save_values "$logs/phase3.values"
cp "$logs/readings.body" "$logs/phase3.body"
committed_records new server1 | grep "^${fresh_hex}" | sort > "$logs/fresh.ids"
fresh_count="$(count_lines < "$logs/fresh.ids")"
((fresh_count >= min_fresh)) ||
    fail "Fresh-prefix restart added no new records: found $fresh_count outcome=new lines with prefix $prefix_fresh"
((phase3_count == n1 + fresh_count)) ||
    fail "/readings has $phase3_count records after the fresh-prefix restart; expected $((n1 + fresh_count))"
duplicate_rows="$(body_record_matches | sort | uniq -d | count_lines)"
((duplicate_rows == 0)) ||
    fail "Duplicate records in /readings after the fresh-prefix restart: $duplicate_rows duplicate rows"
if ! cmp -s "$logs/phase1.values" <(sed -n "1,${n1}p" "$logs/phase3.values"); then
    fail "Fresh-prefix restart changed the $n1 baseline rows"
fi
fresh_dups="$(uniq -d "$logs/fresh.ids")"
[[ -z "$fresh_dups" ]] || fail "Fresh-prefix record IDs are not distinct: $fresh_dups"
overlap="$(comm -12 "$logs/phase1.ids" "$logs/fresh.ids")"
[[ -z "$overlap" ]] || fail "Fresh-prefix records collide with baseline records: $overlap"
while IFS= read -r id; do
    verify_record_value "$logs/phase3.values" "$id"
done < "$logs/fresh.ids"
duplicate_outcomes="$(committed_records duplicate server1 | count_lines)"
((duplicate_outcomes == phase2_duplicate_outcomes)) ||
    fail "Fresh-prefix restart produced $duplicate_outcomes outcome=duplicate lines; expected only the $phase2_duplicate_outcomes reused-prefix duplicates"
new_count="$(committed_records new server1 | count_lines)"
((new_count == n1 + fresh_count)) ||
    fail "Server log has $new_count outcome=new lines after the fresh-prefix restart; expected $((n1 + fresh_count))"

# Phase 4: full reboot. Stop the fleet server, let a node with another fresh
# prefix publish records that the gateway spools while the uplink is down,
# then kill the node and the gateway. Restart the gateway with the same spool
# and the server with the same database: the committed rows must survive and
# the pending records must replay exactly once.
kill -9 "$server_pid" 2>/dev/null || true
wait "$server_pid" 2>/dev/null || true
sleep 0.2
require_alive "$gateway_pid" edge-gateway

start node4 bench/client.json5 env NIXY_RECORD_PREFIX="$prefix_pending" NIXY_INTERVAL_MS="$node_interval_ms" "$bin_dir/node-sim"
node_pid=$!
deadline=$((SECONDS + 15))
pending_spooled=0
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$node_pid" node-sim
    pending_spooled="$(spooled_records gateway1 | grep -c "^${pending_hex}" || true)"
    if ((pending_spooled >= min_pending)); then
        break
    fi
    sleep 0.05
done
((pending_spooled >= min_pending)) ||
    fail "Timed out waiting for $min_pending Spooled records with prefix $prefix_pending while the fleet server was down (saw $pending_spooled)"
kill "$node_pid" 2>/dev/null || true
wait "$node_pid" 2>/dev/null || true
wait_log_quiet gateway1

kill -9 "$gateway_pid" 2>/dev/null || true
wait "$gateway_pid" 2>/dev/null || true
spooled_records gateway1 | grep "^${pending_hex}" | sort > "$logs/pending.ids"
pending_count="$(count_lines < "$logs/pending.ids")"
((pending_count >= min_pending)) ||
    fail "Expected at least $min_pending pending records in the gateway spool, found $pending_count"

start gateway2 bench/gateway.json5 "$bin_dir/edge-gateway" --spool "$logs/spool.db"
gateway2_pid=$!
gateway_pid=$gateway2_pid
deadline=$((SECONDS + 15))
startup_line=""
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    startup_line="$( { sed -n '/^Relaying node telemetry/p' "$logs/gateway2.log" || true; } | sed -n '1p')"
    [[ -n "$startup_line" ]] && break
    sleep 0.1
done
[[ -n "$startup_line" ]] || fail "Restarted gateway did not log its startup line"
startup_pending="$(printf '%s\n' "$startup_line" | sed -nE 's/.*pending=([0-9]+)\)$/\1/p')"
[[ -n "$startup_pending" ]] || fail "Restarted gateway startup line has no pending count: $startup_line"
((startup_pending == pending_count)) ||
    fail "Restarted gateway reports pending=$startup_pending; expected $pending_count pending records from the spool"

start server2 bench/client.json5 "$bin_dir/fleet-server" --db "$logs/fleet.db" 127.0.0.1:0
server2_pid=$!
server_pid=$server2_pid
addr2=""
deadline=$((SECONDS + 15))
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$server_pid" fleet-server
    addr2="$(server_addr server2)"
    [[ -n "$addr2" ]] && break
    sleep 0.1
done
[[ -n "$addr2" ]] || fail "Restarted fleet server did not report a listening address"

wait_replayed "$addr2" "$pending_count"

replay_spooled="$(spooled_records gateway2 | count_lines)"
((replay_spooled == 0)) ||
    fail "Restarted gateway logged $replay_spooled new Spooled lines while replaying the pending records"
committed_records new server2 | sort > "$logs/server2.new"
replayed_new="$(count_lines < "$logs/server2.new")"
((replayed_new == pending_count)) ||
    fail "Restarted fleet server committed $replayed_new new records; expected the $pending_count pending records"
replay_new_dups="$(uniq -d "$logs/server2.new")"
[[ -z "$replay_new_dups" ]] || fail "Pending records were replayed more than once: $replay_new_dups"
missing_replayed="$(comm -23 "$logs/pending.ids" "$logs/server2.new")"
[[ -z "$missing_replayed" ]] || fail "Pending records missing from the restarted server log: $missing_replayed"
unexpected_replayed="$(comm -13 "$logs/pending.ids" "$logs/server2.new")"
[[ -z "$unexpected_replayed" ]] || fail "Restarted server committed unexpected new records: $unexpected_replayed"
server2_duplicates="$(committed_records duplicate server2 | count_lines)"
((server2_duplicates == 0)) ||
    fail "Restarted fleet server logged $server2_duplicates outcome=duplicate lines for the pending replay"
acked_records gateway2 | sort > "$logs/gateway2.acked"
acked_count="$(count_lines < "$logs/gateway2.acked")"
((acked_count == pending_count)) ||
    fail "Restarted gateway logged $acked_count Acked lines; expected the $pending_count pending records"
missing_acks="$(comm -23 "$logs/pending.ids" "$logs/gateway2.acked")"
[[ -z "$missing_acks" ]] || fail "Pending records without an Acked line after the reboot: $missing_acks"
extra_acks="$(comm -13 "$logs/pending.ids" "$logs/gateway2.acked")"
[[ -z "$extra_acks" ]] || fail "Acked records that were not pending at the reboot: $extra_acks"

save_values "$logs/after-replay.values"
cp "$logs/readings.body" "$logs/after-replay.body"
replay_readings="$(body_record_matches | count_lines)"
if ((replay_readings != n1 + fresh_count + pending_count)); then
    fail "Committed rows were lost across the full reboot: /readings has $replay_readings records, expected $((n1 + fresh_count + pending_count))"
fi
duplicate_rows="$(body_record_matches | sort | uniq -d | count_lines)"
((duplicate_rows == 0)) ||
    fail "Duplicate records in /readings after the reboot replay: $duplicate_rows duplicate rows"
if ! cmp -s "$logs/phase3.values" <(sed -n "1,$((n1 + fresh_count))p" "$logs/after-replay.values"); then
    fail "Committed rows changed or were lost across the full reboot: $(diff -u "$logs/phase3.values" <(sed -n "1,$((n1 + fresh_count))p" "$logs/after-replay.values") | sed -n '3,8p' | tr '\n' ' ')"
fi
while IFS= read -r id; do
    verify_record_value "$logs/after-replay.values" "$id"
done < "$logs/pending.ids"

# Phase 5: after the reboot, a node with another fresh prefix publishes new
# records that must reach /readings live.
start node5 bench/client.json5 env NIXY_RECORD_PREFIX="$prefix_live" NIXY_INTERVAL_MS="$node_interval_ms" "$bin_dir/node-sim"
node_pid=$!
deadline=$((SECONDS + 15))
live_new=0
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$server_pid" fleet-server
    require_alive "$node_pid" node-sim
    live_new="$(committed_records new server2 | grep -c "^${live_hex}" || true)"
    if ((live_new >= min_live)); then
        break
    fi
    sleep 0.05
done
((live_new >= min_live)) ||
    fail "Timed out waiting for $min_live live records with prefix $prefix_live after the reboot (saw $live_new)"
kill "$node_pid" 2>/dev/null || true
wait "$node_pid" 2>/dev/null || true
sleep 0.3

wait_drained "$addr2" 0 gateway2 gateway1 gateway2
final_count="$drained_count"
if ! fetch_readings "$addr2" 2>/dev/null; then
    fail "Final GET /readings failed"
fi
is_live || fail "Final /readings response is not live"
save_values "$logs/final.values"
cp "$logs/readings.body" "$logs/final.body"
committed_records new server2 | grep "^${live_hex}" | sort > "$logs/live.ids"
live_count="$(count_lines < "$logs/live.ids")"
((live_count >= min_live)) ||
    fail "Timed out waiting for $min_live live records with prefix $prefix_live after the reboot (saw $live_count)"

# Final assertions across the whole run.
total_expected=$((n1 + fresh_count + pending_count + live_count))
((final_count == total_expected)) ||
    fail "Final /readings has $final_count records; expected $total_expected"
duplicate_rows="$(body_record_matches | sort | uniq -d | count_lines)"
((duplicate_rows == 0)) || fail "Duplicate records in final /readings: $duplicate_rows duplicate rows"

if ! cmp -s "$logs/after-replay.values" <(sed -n "1,$((n1 + fresh_count + pending_count))p" "$logs/final.values"); then
    fail "Live records changed or displaced the rows committed before the reboot"
fi

spooled_records gateway1 gateway2 | sort -u > "$logs/all.ids"
all_count="$(count_lines < "$logs/all.ids")"
((all_count == total_expected)) ||
    fail "Gateway logs have $all_count distinct Spooled records; expected $total_expected"
((all_count <= window_limit)) ||
    fail "Distinct Spooled record count $all_count exceeds the $window_limit-reading /readings window"
readings_records > "$logs/final.records"
records_to_json_arrays < "$logs/all.ids" | sort > "$logs/all.arrays"
missing_from_readings="$(comm -23 "$logs/all.arrays" "$logs/final.records")"
[[ -z "$missing_from_readings" ]] || fail "Spooled records missing from /readings: $missing_from_readings"
unexpected_readings="$(comm -13 "$logs/all.arrays" "$logs/final.records")"
[[ -z "$unexpected_readings" ]] || fail "/readings has records that were never spooled: $unexpected_readings"

acked_records gateway1 gateway2 | sort -u > "$logs/all.acked"
missing_acks="$(comm -23 "$logs/all.ids" "$logs/all.acked")"
[[ -z "$missing_acks" ]] || fail "Spooled records without an Acked line: $missing_acks"
extra_acks="$(comm -13 "$logs/all.ids" "$logs/all.acked")"
[[ -z "$extra_acks" ]] || fail "Acked records that were never spooled: $extra_acks"

committed_records new server1 server2 | sort > "$logs/all.new"
new_count="$(count_lines < "$logs/all.new")"
((new_count == total_expected)) ||
    fail "Server logs have $new_count outcome=new lines; expected $total_expected"
new_dups="$(uniq -d "$logs/all.new")"
[[ -z "$new_dups" ]] || fail "Server logs have more than one outcome=new line for records: $new_dups"
missing_new="$(comm -23 "$logs/all.ids" "$logs/all.new")"
[[ -z "$missing_new" ]] || fail "Server logs have no outcome=new line for records: $missing_new"
extra_new="$(comm -13 "$logs/all.ids" "$logs/all.new")"
[[ -z "$extra_new" ]] || fail "Server logs have outcome=new lines for records that were never spooled: $extra_new"

committed_records duplicate server1 server2 | sort > "$logs/all.duplicate"
duplicate_count="$(count_lines < "$logs/all.duplicate")"
((duplicate_count == phase2_duplicate_outcomes)) ||
    fail "Server logs have $duplicate_count outcome=duplicate lines; expected the $phase2_duplicate_outcomes from the reused-prefix restart"
duplicate_dups="$(uniq -d "$logs/all.duplicate")"
[[ -z "$duplicate_dups" ]] || fail "Server logs have more than one outcome=duplicate line for records: $duplicate_dups"
extra_duplicates="$(comm -13 "$logs/phase1.ids" "$logs/all.duplicate")"
[[ -z "$extra_duplicates" ]] ||
    fail "Server logs report outcome=duplicate outside the reused-prefix baseline records: $extra_duplicates"

while IFS= read -r id; do
    verify_record_value "$logs/final.values" "$id"
done < "$logs/all.ids"

echo "Restart bench passed: $n1 baseline records committed, $phase2_duplicate_outcomes duplicate outcomes with reused prefix, $fresh_count fresh-prefix records, $pending_count pending replayed once after reboot, $live_count live records, 0 duplicates"