#!/usr/bin/env bash
set -euo pipefail

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
cargo build --locked --bins
bin_dir="${CARGO_TARGET_DIR:-target}/debug"
logs="$(mktemp -d)"
pids=()

cleanup() {
    local status=$?
    if ((${#pids[@]})); then
        kill "${pids[@]}" 2>/dev/null || true
        wait "${pids[@]}" 2>/dev/null || true
    fi
    if ((status != 0)); then
        for log in "$logs/gateway.log" "$logs/server.log" "$logs/node.log"; do
            if [[ -f "$log" ]]; then
                printf '\n--- %s ---\n' "$log" >&2
                cat "$log" >&2
            fi
        done
    fi
    rm -rf -- "$logs"
}
trap cleanup EXIT

start() {
    local log="$1" config="$2"
    shift 2
    ZENOH_CONFIG="$config" "$@" >"$logs/$log.log" 2>&1 &
    pids+=("$!")
}

check_processes() {
    for pid in "${pids[@]}"; do
        if ! kill -0 "$pid" 2>/dev/null; then
            echo "Bench process $pid exited during the readiness check" >&2
            exit 1
        fi
    done
}

start gateway bench/gateway.json5 "$bin_dir/edge-gateway"
start node bench/client.json5 env NIXY_RECORD_PREFIX=0 "$bin_dir/node-sim"

# Hold both processes without a fleet server for at least three seconds.
for _ in {1..30}; do
    check_processes
    sleep 0.1
done
check_processes

if ! grep -Fq 'Relaying node telemetry' "$logs/gateway.log"; then
    echo "Gateway did not log that it is relaying without a fleet server" >&2
    exit 1
fi
echo "Gateway and node stayed up for 3 seconds without the fleet server."

start server bench/client.json5 "$bin_dir/fleet-server" 127.0.0.1:0

node='[1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1]'
deadline=$((SECONDS + 30))
body=""
while ((SECONDS < deadline)); do
    check_processes
    addr="$(sed -n 's/^Fleet HTTP API listening on //p' "$logs/server.log")"
    if [[ -n "$addr" ]] &&
        body="$(curl --noproxy '*' --fail --silent --max-time 1 "http://$addr/readings")" &&
        [[ "$body" == *"\"node\":$node"* && "$body" == *'"temperature_centi_c":'* ]]; then
        echo "Readiness bench passed: readings reached the API after the fleet server started."
        exit 0
    fi
    sleep 0.2
done

printf 'Timed out waiting for readings after starting the fleet server; last response: %s\n' "${body:-none}" >&2
exit 1
