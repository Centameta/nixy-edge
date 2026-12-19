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
    rm -f -- "$logs/gateway.log" "$logs/server.log" "$logs/node.log"
    rmdir -- "$logs"
}
trap cleanup EXIT

start() {
    local log="$1" config="$2"
    shift 2
    ZENOH_CONFIG="$config" "$@" >"$logs/$log.log" 2>&1 &
    pids+=("$!")
}

start gateway bench/gateway.json5 "$bin_dir/edge-gateway"
start server bench/client.json5 "$bin_dir/fleet-server" 127.0.0.1:0

# Wait for the fleet server to bind before starting the node. The gateway now
# accepts node telemetry before an upstream subscriber exists and drops
# early samples, so starting the node first can lose the record-1 reading
# that this check asserts on.
addr=""
for _ in {1..150}; do
    for pid in "${pids[@]}"; do
        if ! kill -0 "$pid" 2>/dev/null; then
            echo "Bench process $pid exited before telemetry arrived" >&2
            exit 1
        fi
    done
    addr="$(sed -n 's/^Fleet HTTP API listening on //p' "$logs/server.log")"
    [[ -n "$addr" ]] && break
    sleep 0.1
done
if [[ -z "$addr" ]]; then
    echo "Fleet server did not report a listening address" >&2
    exit 1
fi
# Give the server's telemetry subscriber a moment to declare after binding.
sleep 0.5

start node bench/client.json5 env NIXY_RECORD_PREFIX=0 "$bin_dir/node-sim"

node='[1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1]'
first="{\"node\":$node,\"record\":[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,1],\"temperature_centi_c\":2001}"
second="{\"node\":$node,\"record\":[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,2],\"temperature_centi_c\":2002}"
expected="[$first,$second"
deadline=$((SECONDS + 30))
while ((SECONDS < deadline)); do
    for pid in "${pids[@]}"; do
        if ! kill -0 "$pid" 2>/dev/null; then
            echo "Bench process $pid exited before telemetry arrived" >&2
            exit 1
        fi
    done
    addr="$(sed -n 's/^Fleet HTTP API listening on //p' "$logs/server.log")"
    if [[ -n "$addr" ]] &&
        body="$(curl --noproxy '*' --fail --silent --max-time 1 "http://$addr/readings")"; then
        if [[ "$body" == "$expected]" || "$body" == "$expected,"* ]]; then
            echo "Bench passed: first two readings reached the API with their original IDs and values."
            if [[ "${1:-}" == "--dashboard" ]]; then
                page="$(curl --noproxy '*' --fail --show-error --silent --max-time 2 "http://$addr/")"
                if [[ "$page" != *"<title>Nixy Edge Dashboard</title>"* ]]; then
                    echo "Dashboard HTML not found at the fleet server root" >&2
                    exit 1
                fi
                echo "Bench passed: dashboard is served at the fleet server root."
            fi
            exit 0
        fi
    fi
    sleep 0.2
done

printf 'Timed out waiting for the expected readings; last response: %s\n' "${body:-none}" >&2
exit 1
