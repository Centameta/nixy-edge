#!/usr/bin/env bash
#
# bench/check-mobile-dedupe.sh — end-to-end dedupe bench: phone + Pi receivers.
#
# Starts edge-gateway (Pi, bench/gateway.json5, hosts the router at
# 127.0.0.1:17447, --spool pi.db), fleet-server (bench/client.json5,
# --db fleet.db 127.0.0.1:0), mobile-gateway (phone, bench/client.json5,
# --store phone.db --ui-dir dist 127.0.0.1:0) and node-sim
# (NIXY_RECORD_PREFIX=0 NIXY_INTERVAL_MS=200). Both gateways subscribe to
# bench/nodes/telemetry on the same router and spool the same record IDs.
#
# With the server up it asserts:
#   * both gateway logs carry Spooled for the same record IDs
#   * the server log has exactly one outcome=new and at least one
#     outcome=duplicate per record
#   * /readings has one row per distinct (node_id, record_id), zero duplicate
#     rows
#   * both gateways ACK every spooled record
#   * phone /api/status has pending=0 and phone /api/readings has no
#     duplicate IDs
#
# Then stops the server, waits for at least three more Spooled on both
# gateways during the outage, restarts the server with the same --db, and
# re-asserts one row per record with duplicates only ever logged as
# outcome=duplicate.
#
# Prints: Mobile dedupe bench passed: N records, one row each across phone
# and Pi, D duplicate outcomes, 0 duplicate rows
set -euo pipefail
export LC_ALL=C

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."

source bench/lib.sh

dist=apps/mobile-ui/dist
if [[ ! -f "$dist/index.html" ]]; then
    echo "Build the mobile UI first: (cd apps/mobile-ui && trunk build --locked)" >&2
    exit 1
fi
dash_dist=apps/dashboard/dist
if [[ ! -f "$dash_dist/index.html" ]]; then
    echo "Build the dashboard first: (cd apps/dashboard && trunk build --locked)" >&2
    exit 1
fi
cargo build --locked --bins
bin_dir="${CARGO_TARGET_DIR:-target}/debug"

BENCH_LOGS=(gateway server1 server2 phone node)
min_initial=3
min_outage=3
drain_deadline_s=60
outage_deadline_s=40
startup_deadline_s=15

fail() { printf 'check-mobile-dedupe: %s\n' "$*" >&2; exit 1; }

# Exit if any of the named pids no longer refers to a live process.
require_alive() {
    local pid
    for pid in "$@"; do
        kill -0 "$pid" 2>/dev/null || fail "bench process pid $pid exited before the bench finished"
    done
}

server_addr() { sed -n 's/^Fleet HTTP API listening on //p' "$logs/$1.log"; }
phone_addr()  { sed -n 's/^Mobile gateway HTTP API listening on //p' "$logs/$1.log"; }

fetch_readings() {
    request -D "$logs/readings.headers" -o "$logs/readings.body" "http://$1/readings"
}
fetch_phone_readings() {
    request -D "$logs/phone-readings.headers" -o "$logs/phone-readings.body" "http://$1/api/readings"
}
fetch_phone_status() {
    request -o "$logs/phone-status.body" "http://$1/api/status"
}
phone_pending() {
    grep -o '"pending":[0-9]*' "$logs/phone-status.body" | head -1 | grep -o '[0-9]*$' || true
}

# "node record" lines (lowercase hex) extracted from gateway logs.
spooled_pairs() {
    local log
    for log in "$@"; do
        sed -n 's/^Spooled node=\([0-9a-f]\{32\}\) record=\([0-9a-f]\{32\}\)$/\1 \2/p' "$logs/$log.log"
    done
}
acked_pairs() {
    local log
    for log in "$@"; do
        sed -n 's/^Acked node=\([0-9a-f]\{32\}\) record=\([0-9a-f]\{32\}\) pending=[0-9]*$/\1 \2/p' "$logs/$log.log"
    done
}
commit_pairs() {
    local log
    for log in "$@"; do
        sed -n 's/^Committed node=\([0-9a-f]\{32\}\) record=\([0-9a-f]\{32\}\) outcome=\([a-z]*\)$/\1 \2 \3/p' "$logs/$log.log"
    done
}

# Converts one decimal JSON byte array ("[1,2,3]") to lowercase hex.
json_array_to_hex() {
    local arr="$1" out="" i v
    arr="${arr#[}"; arr="${arr%]}"
    for v in ${arr//,/ }; do
        [[ -n $v ]] || continue
        printf -v hexbyte '%02x' "$v"
        out+="$hexbyte"
    done
    printf '%s' "$out"
}

# "node record" pair lines parsed from a readings JSON body.
pairs_from_body() {
    local -a node_arrays=() record_arrays=()
    local i
    mapfile -t node_arrays   < <(grep -o '"node":\[[0-9,]*\]'   "$1" | sed 's/"node":\[//;s/\]//')
    mapfile -t record_arrays < <(grep -o '"record":\[[0-9,]*\]' "$1" | sed 's/"record":\[//;s/\]//')
    for ((i = 0; i < ${#node_arrays[@]} && i < ${#record_arrays[@]}; i++)); do
        printf '%s %s\n' "$(json_array_to_hex "${node_arrays[i]}")" "$(json_array_to_hex "${record_arrays[i]}")"
    done
}

# Number of log lines with a given outcome for one record.
outcome_count() {
    grep -cF "node=$1 record=$2 outcome=$3" "$logs/$4.log" 2>/dev/null || true
}

# Fail if /readings (or /api/readings) body violates the dedupe invariants
# against the expected (node, record) pair file.
assert_readings_body() {
    local body="$1" label="$2" expected_pairs="$3" want_count="$4"
    local dup missing unexpected
    pairs_from_body "$body" > "$logs/body.pairs"
    dup=$(sort "$logs/body.pairs" | uniq -d | count_lines)
    ((dup == 0)) || fail "$label: $dup duplicate row(s)"
    if [[ $(count_lines < "$logs/body.pairs") -ne "$want_count" ]]; then
        fail "$label: $(count_lines < "$logs/body.pairs") rows, expected $want_count (one per distinct node_id/record_id)"
    fi
    mapfile -t missing < <(comm -23 <(sort -u "$logs/body.pairs") "$expected_pairs")
    mapfile -t unexpected < <(comm -13 <(sort -u "$logs/body.pairs") "$expected_pairs")
    if (( ${#missing[@]} > 0 || ${#unexpected[@]} > 0 )); then
        fail "$label: row set mismatch (missing: ${missing[*]}; unexpected: ${unexpected[*]})"
    fi
}

# Writes the sorted distinct Spooled (node record) pairs of each gateway to
# $logs/gw.pairs and $logs/ph.pairs. Succeeds only if both gateways logged the
# same record set and neither log changed while the snapshot was being read.
snapshot_spooled_pairs() {
    local last_gw last_ph
    last_gw=$(tail -n 1 "$logs/gateway.log" 2>/dev/null || true)
    last_ph=$(tail -n 1 "$logs/phone.log" 2>/dev/null || true)
    spooled_pairs gateway | sort -u > "$logs/gw.pairs"
    spooled_pairs phone | sort -u > "$logs/ph.pairs"
    [[ $last_gw == "$(tail -n 1 "$logs/gateway.log" 2>/dev/null || true)" ]] || return 1
    [[ $last_ph == "$(tail -n 1 "$logs/phone.log" 2>/dev/null || true)" ]] || return 1
    cmp -s "$logs/gw.pairs" "$logs/ph.pairs"
}

# Wait until both gateways are idle (last line Acked ... pending=0), the phone
# reports pending=0, both logs spooled the same record set, every spooled
# record is ACKed, and the server outcome log matches: exactly one
# outcome=new and at least one outcome=duplicate per record. The readings
# views are fetched and the spooled sets re-checked afterwards so a record
# that arrives mid-check cannot cause a false mismatch.
reach_drained_state() {
    local deadline=$((SECONDS + drain_deadline_s))
    local last_gw="" last_ph="" pending="" gw_count=0
    local unacked_gw=() unacked_ph=()
    local node record new_n dup_n

    while ((SECONDS < deadline)); do
        require_alive "$gateway_pid" "$server1_pid" "$phone_pid" "$node_pid"
        last_gw=$(tail -n 1 "$logs/gateway.log" 2>/dev/null || true)
        last_ph=$(tail -n 1 "$logs/phone.log" 2>/dev/null || true)
        [[ $last_gw =~ ^Acked\ node=[0-9a-f]{32}\ record=[0-9a-f]{32}\ pending=0$ ]] || continue
        [[ $last_ph =~ ^Acked\ node=[0-9a-f]{32}\ record=[0-9a-f]{32}\ pending=0$ ]] || continue
        fetch_phone_status "$phone_addr" || continue
        pending=$(phone_pending)
        [[ $pending == 0 ]] || continue
        snapshot_spooled_pairs || continue
        gw_count=$(count_lines < "$logs/gw.pairs")
        (( gw_count >= min_initial )) || continue
        fetch_readings "$server1_addr" || continue
        fetch_phone_readings "$phone_addr" || continue
        # If either gateway spooled another record while we fetched, retry
        # with a fresh snapshot.
        spooled_pairs gateway | sort -u > "$logs/gw.pairs.after"
        spooled_pairs phone | sort -u > "$logs/ph.pairs.after"
        cmp -s "$logs/gw.pairs" "$logs/gw.pairs.after" || continue
        cmp -s "$logs/ph.pairs" "$logs/ph.pairs.after" || continue
        # Both gateways ACK every spooled record.
        mapfile -t unacked_gw < <(comm -23 "$logs/gw.pairs" <(acked_pairs gateway | sort -u))
        mapfile -t unacked_ph < <(comm -23 "$logs/ph.pairs" <(acked_pairs phone | sort -u))
        (( ${#unacked_gw[@]} == 0 && ${#unacked_ph[@]} == 0 )) || \
            fail "Spooled records without an Acked line: ${unacked_gw[*]} ${unacked_ph[*]}"
        # Exactly one outcome=new and at least one outcome=duplicate per record.
        while IFS=' ' read -r node record; do
            new_n=$(outcome_count "$node" "$record" new server1)
            dup_n=$(outcome_count "$node" "$record" duplicate server1)
            (( new_n == 1 )) || fail "expected exactly one outcome=new for node=$node record=$record, got $new_n"
            (( dup_n >= 1 )) || fail "missing outcome=duplicate for node=$node record=$record"
        done < "$logs/gw.pairs"
        # /readings: one row per distinct (node_id, record_id), no duplicates.
        assert_readings_body "$logs/readings.body" "/readings" "$logs/gw.pairs" "$gw_count"
        # Phone /api/readings: no duplicate IDs, same row set.
        assert_readings_body "$logs/phone-readings.body" "phone /api/readings" "$logs/gw.pairs" "$gw_count"
        return 0
    done
    fail "timed out waiting for the drained state (gateway/phone spooled=$gw_count, phone pending=$pending)"
}

# Same drained-state assertions across both server logs (phase A + phase B),
# applied to the full logs once both gateways are idle again after the outage.
assert_final_state() {
    local deadline=$((SECONDS + drain_deadline_s))
    local last_gw="" last_ph="" pending="" n=0 D=0
    local unacked_gw=() unacked_ph=()
    local node record new_n dup_n committed_line pair
    local -a committed=()

    while ((SECONDS < deadline)); do
        require_alive "$gateway_pid" "$server2_pid" "$phone_pid" "$node_pid"
        last_gw=$(tail -n 1 "$logs/gateway.log" 2>/dev/null || true)
        last_ph=$(tail -n 1 "$logs/phone.log" 2>/dev/null || true)
        [[ $last_gw =~ ^Acked\ node=[0-9a-f]{32}\ record=[0-9a-f]{32}\ pending=0$ ]] || continue
        [[ $last_ph =~ ^Acked\ node=[0-9a-f]{32}\ record=[0-9a-f]{32}\ pending=0$ ]] || continue
        fetch_phone_status "$phone_addr" || continue
        pending=$(phone_pending)
        [[ $pending == 0 ]] || continue
        snapshot_spooled_pairs || continue
        n=$(count_lines < "$logs/gw.pairs")
        (( n >= min_initial + min_outage )) || continue
        fetch_readings "$server2_addr" || continue
        fetch_phone_readings "$phone_addr" || continue
        spooled_pairs gateway | sort -u > "$logs/gw.pairs.after"
        spooled_pairs phone | sort -u > "$logs/ph.pairs.after"
        cmp -s "$logs/gw.pairs" "$logs/gw.pairs.after" || continue
        cmp -s "$logs/ph.pairs" "$logs/ph.pairs.after" || continue
        # Both gateways ACK every spooled record.
        mapfile -t unacked_gw < <(comm -23 "$logs/gw.pairs" <(acked_pairs gateway | sort -u))
        mapfile -t unacked_ph < <(comm -23 "$logs/ph.pairs" <(acked_pairs phone | sort -u))
        (( ${#unacked_gw[@]} == 0 && ${#unacked_ph[@]} == 0 )) || \
            fail "Spooled records without an Acked line: ${unacked_gw[*]} ${unacked_ph[*]}"
        # Every Committed line names a record some gateway spooled. Snapshot
        # the spool after reading the commits so a concurrently spooled record
        # is not mistaken for an unspooled one.
        mapfile -t committed < <(commit_pairs server1 server2)
        spooled_pairs gateway phone | sort -u > "$logs/all.pairs"
        for committed_line in "${committed[@]+"${committed[@]}"}"; do
            pair="${committed_line% *}"
            grep -qFx "$pair" "$logs/all.pairs" || \
                fail "server committed a record no gateway spooled: $pair"
        done
        # Per record across both server logs: exactly one outcome=new, >=1
        # outcome=duplicate.
        while IFS=' ' read -r node record; do
            new_n=$(outcome_count "$node" "$record" new server1)
            new_n=$((new_n + $(outcome_count "$node" "$record" new server2)))
            dup_n=$(outcome_count "$node" "$record" duplicate server1)
            dup_n=$((dup_n + $(outcome_count "$node" "$record" duplicate server2)))
            (( new_n == 1 )) || fail "expected exactly one outcome=new for node=$node record=$record across both server runs, got $new_n"
            (( dup_n >= 1 )) || fail "missing outcome=duplicate for node=$node record=$record"
            D=$((D + dup_n))
        done < "$logs/gw.pairs"
        # /readings: one row per distinct (node_id, record_id), no duplicates.
        assert_readings_body "$logs/readings.body" "/readings" "$logs/gw.pairs" "$n"
        # Phone /api/readings: no duplicate IDs, same row set.
        assert_readings_body "$logs/phone-readings.body" "phone /api/readings" "$logs/gw.pairs" "$n"

        printf 'Mobile dedupe bench passed: %d records, one row each across phone and Pi, %d duplicate outcomes, 0 duplicate rows\n' "$n" "$D"
        return 0
    done
    fail "timed out waiting for the post-outage drained state (records=$n, phone pending=$pending)"
}

# ---- topology ------------------------------------------------------------

echo "check-mobile-dedupe: starting topology" >&2

setup_logs

start gateway bench/gateway.json5 "$bin_dir/edge-gateway" --spool "$logs/pi.db"
gateway_pid=$!
deadline=$((SECONDS + startup_deadline_s))
while ! grep -qm1 'Relaying node telemetry through durable spool' "$logs/gateway.log"; do
    require_alive "$gateway_pid"
    ((SECONDS >= deadline)) && fail "edge-gateway did not start"
    sleep 0.05
done

start server1 bench/client.json5 "$bin_dir/fleet-server" --db "$logs/fleet.db" 127.0.0.1:0
server1_pid=$!
server1_addr=""
deadline=$((SECONDS + startup_deadline_s))
while [[ -z "$server1_addr" ]]; do
    require_alive "$gateway_pid" "$server1_pid"
    ((SECONDS >= deadline)) && fail "fleet server did not report a listening address"
    sleep 0.05
    server1_addr=$(server_addr server1)
done

start phone bench/client.json5 "$bin_dir/mobile-gateway" --store "$logs/phone.db" --ui-dir "$dist" 127.0.0.1:0
phone_pid=$!
phone_addr=""
deadline=$((SECONDS + startup_deadline_s))
while [[ -z "$phone_addr" ]]; do
    require_alive "$gateway_pid" "$server1_pid" "$phone_pid"
    ((SECONDS >= deadline)) && fail "mobile gateway did not report a listening address"
    sleep 0.05
    phone_addr=$(phone_addr phone)
done

start node bench/client.json5 env NIXY_RECORD_PREFIX=0 NIXY_INTERVAL_MS=200 "$bin_dir/node-sim"
node_pid=$!

# ---- phase A: server up --------------------------------------------------

echo "check-mobile-dedupe: phase A (server up, draining)" >&2
reach_drained_state

# ---- phase B: server outage and replay -----------------------------------

echo "check-mobile-dedupe: phase B (server outage)" >&2
kill -9 "$server1_pid"
for ((i = 0; i < 100; i++)); do
    kill -0 "$server1_pid" 2>/dev/null || break
    sleep 0.05
done
kill -0 "$server1_pid" 2>/dev/null && fail "fleet server did not exit after kill -9"

# Baseline spool counts right at the kill; the outage must add >= min_outage
# more Spooled lines on both gateways.
base_gw=$(count_lines < <(spooled_pairs gateway))
base_ph=$(count_lines < <(spooled_pairs phone))
deadline=$((SECONDS + outage_deadline_s))
gw_count="$base_gw" ph_count="$base_ph"
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" "$phone_pid" "$node_pid"
    gw_count=$(count_lines < <(spooled_pairs gateway))
    ph_count=$(count_lines < <(spooled_pairs phone))
    (( gw_count >= base_gw + min_outage && ph_count >= base_ph + min_outage )) && break
    sleep 0.05
done
(( gw_count >= base_gw + min_outage && ph_count >= base_ph + min_outage )) || \
    fail "server outage produced too few new spools (gateway $gw_count < $((base_gw + min_outage)), phone $ph_count < $((base_ph + min_outage)))"

echo "check-mobile-dedupe: restarting fleet server with the same --db" >&2
start server2 bench/client.json5 "$bin_dir/fleet-server" --db "$logs/fleet.db" 127.0.0.1:0
server2_pid=$!
server2_addr=""
deadline=$((SECONDS + startup_deadline_s))
while [[ -z "$server2_addr" ]]; do
    require_alive "$gateway_pid" "$server2_pid" "$phone_pid" "$node_pid"
    ((SECONDS >= deadline)) && fail "restarted fleet server did not report a listening address"
    sleep 0.05
    server2_addr=$(server_addr server2)
done

echo "check-mobile-dedupe: phase B (draining after restart)" >&2
assert_final_state
