#!/usr/bin/env bash
set -euo pipefail

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
source bench/lib.sh
cargo build --locked --bins
bin_dir="${CARGO_TARGET_DIR:-target}/debug"
setup_logs
bench_exit_context="during the readiness check"

start gateway bench/gateway.json5 "$bin_dir/edge-gateway" --spool "$logs/spool.db"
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

start server bench/client.json5 "$bin_dir/fleet-server" --db "$logs/fleet.db" 127.0.0.1:0

node='[1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1]'
deadline=$((SECONDS + 30))
body=""
while ((SECONDS < deadline)); do
    check_processes
    addr="$(fleet_addr)"
    if [[ -n "$addr" ]] &&
        body="$(request --max-time 1 "http://$addr/readings" 2>/dev/null)" &&
        [[ "$body" == *"\"node\":$node"* && "$body" == *'"temperature_centi_c":'* ]]; then
        echo "Readiness bench passed: readings reached the API after the fleet server started."
        exit 0
    fi
    sleep 0.2
done

printf 'Timed out waiting for readings after starting the fleet server; last response: %s\n' "${body:-none}" >&2
exit 1
