#!/usr/bin/env bash
# Verifies the live simulated node: device firmware running in LabWired sends
# its UART output through the gateway field link to /readings, and a POST
# /config reaches the running firmware, which confirms it and speeds up. The
# server must report no faults.
# Usage: bench/check-sim-link.sh [device.yaml]
set -euo pipefail
export LC_ALL=C

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
source bench/lib.sh
device="${1:-devices/stm32-bme280/device.yaml}"
node_id="$(device_node_id "$device")"
node="$(hex_id_json "$node_id")"
cargo build --locked --bins
bin_dir="${CARGO_TARGET_DIR:-target}/debug"
setup_logs
bench_exit_context="during the simulated link check"

fail() {
    printf '%s\n' "$*" >&2
    exit 1
}

# Prints the record IDs of this node's committed readings.
records() {
    request "http://$addr/readings" |
        { grep -oE '"node":\[[0-9,]*\],"record":\[[0-9,]*\]' || true; } |
        { grep -F "\"node\":$node," || true; }
}

# Waits until at least $1 readings are committed, for at most $2 seconds.
wait_for_records() {
    local wanted="$1" deadline=$((SECONDS + $2)) count=0
    while ((SECONDS <= deadline)); do
        check_processes
        count="$(records | count_lines)"
        ((count >= wanted)) && return 0
        sleep 0.1
    done
    fail "Expected $wanted readings from the simulated node, got $count"
}

start_sim_chain "$device"
wait_for_records 3 30

interval_ms=200
config="{\"node\":$node,\"revision\":1,\"interval_ms\":$interval_ms}"
request -o /dev/null -H 'Content-Type: application/json' --data "$config" "http://$addr/config"
deadline=$((SECONDS + 10))
until [[ "$(request "http://$addr/config")" == "[$config]" ]]; do
    check_processes
    ((SECONDS < deadline)) || fail "The firmware did not confirm the configuration"
    sleep 0.1
done

# Ten readings take over ten seconds at the reference one-second interval and
# about two and a half at the new one.
wait_for_records $(($(records | count_lines) + 10)) 6

records >"$logs/records"
duplicates="$(sort "$logs/records" | uniq -d | count_lines)"
((duplicates == 0)) || fail "/readings has $duplicates duplicate records"
if grep -F 'outcome=duplicate' "$logs/server.log"; then
    fail "The fleet server received a record twice"
fi
faults="$(request "http://$addr/faults")"
[[ "$faults" == "[]" ]] || fail "A clean run reported faults: $faults"

echo "Simulated link bench passed: $(count_lines <"$logs/records") records from LabWired firmware, config confirmed, 0 duplicates, 0 faults"
