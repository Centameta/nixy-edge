#!/usr/bin/env bash
set -euo pipefail

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
source bench/lib.sh
cargo build --locked --bins
bin_dir="${CARGO_TARGET_DIR:-target}/debug"
setup_logs
bench_exit_context="before telemetry arrived"

start gateway bench/gateway.json5 "$bin_dir/edge-gateway" --spool "$logs/spool.db"
start server bench/client.json5 "$bin_dir/fleet-server" --db "$logs/fleet.db" 127.0.0.1:0

# Wait for the fleet server to bind before starting the node. The gateway now
# spools early samples and replays them once the server queryable is reachable,
# but waiting here keeps the first two readings deterministic for this check.
addr=""
for _ in {1..150}; do
    check_processes
    addr="$(fleet_addr)"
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
    check_processes
    addr="$(fleet_addr)"
    if [[ -n "$addr" ]] &&
        body="$(request --max-time 1 "http://$addr/readings" 2>/dev/null)"; then
        if [[ "$body" == "$expected]" || "$body" == "$expected,"* ]]; then
            echo "Bench passed: first two readings reached the API with their original IDs and values."
            if [[ "${1:-}" == "--dashboard" ]]; then
                page="$(request "http://$addr/")"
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
