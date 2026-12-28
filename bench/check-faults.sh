#!/usr/bin/env bash
# Injects every fault type into the live simulated chain and requires each
# injected fault once in /faults and once on the rendered dashboard, with
# nothing extra. bench/check-sim-link.sh proves that a clean run reports none.
# Usage: bench/check-faults.sh [device.yaml]
set -euo pipefail
export LC_ALL=C.UTF-8

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
source bench/lib.sh
device="${1:-devices/stm32-bme280/device.yaml}"
scenario=bench/faults.yaml
wanted="$(grep -c 'kind:' "$scenario")"
find_chrome >/dev/null
cargo build --locked --bins
bin_dir="${CARGO_TARGET_DIR:-target}/debug"
setup_logs
bench_exit_context="during the fault check"

fail() {
    printf '%s\n' "$*" >&2
    exit 1
}

start_sim_chain "$device" --faults "$scenario" --fault-log "$logs/injected.jsonl"

# The silent fault comes last and is detected a few intervals after it starts.
deadline=$((SECONDS + 90))
until (($(request "http://$addr/faults" | fault_ids | count_lines) >= wanted)) &&
    (($(fault_ids <"$logs/injected.jsonl" | count_lines) == wanted)); do
    check_processes
    ((SECONDS < deadline)) || fail "Timed out waiting for $wanted faults"
    sleep 0.2
done

# Wait until the node reports again, then a little longer, so that an extra
# fault caused by its return would show.
deadline=$((SECONDS + 30))
returned="$(grep -c 'outcome=new' "$logs/server.log")"
while (($(grep -c 'outcome=new' "$logs/server.log") < returned + 3)); do
    check_processes
    ((SECONDS < deadline)) || fail "The node did not report again after its silence"
    sleep 0.2
done

page="$(render "http://$addr/")"
injected="$(fault_ids <"$logs/injected.jsonl")"
detected="$(request "http://$addr/faults" | fault_ids)"
shown="$(fault_ids <<<"$page")"
[[ "$detected" == "$injected" ]] ||
    fail "Injected and detected faults differ."$'\n'"Injected:"$'\n'"$injected"$'\n'"Detected:"$'\n'"$detected"
[[ "$shown" == "$injected" ]] ||
    fail "Injected faults and the dashboard differ."$'\n'"Injected:"$'\n'"$injected"$'\n'"Dashboard:"$'\n'"$shown"
kinds="$(sed 's/-.*//' <<<"$injected" | sort -u | count_lines)"
((kinds == 4)) || fail "Expected all four fault types, got $kinds"

# The page must also show a reading that the chain stored.
temperature="$(sed -nE 's/.*id="latest-temperature">(-?)([0-9]+)\.([0-9]{2}) .*/\1 \2\3/p' <<<"$page")"
[[ -n "$temperature" ]] || fail "The dashboard shows no temperature"
temperature="${temperature%% *}$((10#${temperature##* }))"
request "http://$addr/readings" | grep -qE "\"temperature_centi_c\":$temperature[,}]" ||
    fail "The dashboard shows $temperature hundredths, which is not in /readings"

echo "Fault bench passed: $wanted injected faults detected and shown once each, live reading rendered, no extra faults"
