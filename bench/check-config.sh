#!/usr/bin/env bash
set -euo pipefail

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
source bench/lib.sh
cargo build --locked --bins
bin_dir="${CARGO_TARGET_DIR:-target}/debug"
setup_logs
bench_exit_context="before the config check finished"

start gateway bench/gateway.json5 "$bin_dir/edge-gateway" --spool "$logs/spool.db"
start server bench/client.json5 "$bin_dir/fleet-server" --db "$logs/fleet.db" 127.0.0.1:0
start node bench/client.json5 env NIXY_RECORD_PREFIX=0 "$bin_dir/node-sim"

node='[1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1]'

deadline=$((SECONDS + 30))
addr=""
while ((SECONDS < deadline)); do
    check_processes
    addr="$(fleet_addr)"
    if [[ -n "$addr" ]] &&
        grep -Fq 'Listening for reporting config on bench/nodes/config' "$logs/node.log" &&
        grep -Fq 'Publishing simulated STM32 readings' "$logs/node.log"; then
        break
    fi
    sleep 0.1
done
if [[ -z "$addr" ]]; then
    echo "Fleet server did not report its HTTP address" >&2
    exit 1
fi
if ! grep -Fq 'Publishing simulated STM32 readings' "$logs/node.log"; then
    echo "node-sim did not subscribe to config and start publishing" >&2
    exit 1
fi

# Allow the node's config subscription to propagate through the router.
sleep 0.5

status="$(curl --noproxy '*' --silent --output /dev/null --write-out '%{http_code}' --max-time 2 \
    -H 'Content-Type: application/json' \
    --data "{\"node\":$node,\"revision\":0,\"interval_ms\":250}" \
    "http://$addr/config")"
if [[ "$status" != 400 ]]; then
    echo "POST /config accepted zero revision: HTTP $status" >&2
    exit 1
fi
status="$(curl --noproxy '*' --silent --output /dev/null --write-out '%{http_code}' --max-time 2 \
    -H 'Content-Type: application/json' \
    --data "{\"node\":$node,\"revision\":1,\"interval_ms\":0}" \
    "http://$addr/config")"
if [[ "$status" != 400 ]]; then
    echo "POST /config accepted zero interval: HTTP $status" >&2
    exit 1
fi

desired="{\"node\":$node,\"revision\":2,\"interval_ms\":200}"
needle="\"node\":$node,\"revision\":2,\"interval_ms\":200"

post_desired() {
    request -H 'Content-Type: application/json' --data "$desired" "http://$addr/config"
}

post_desired >/dev/null

deadline=$((SECONDS + 20))
next_post=$((SECONDS + 2))
applied=""
while ((SECONDS < deadline)); do
    check_processes
    if applied="$(request "http://$addr/config" 2>/dev/null)" && [[ "$applied" == *"$needle"* ]]; then
        break
    fi
    if ((SECONDS >= next_post)); then
        post_desired >/dev/null
        next_post=$((SECONDS + 2))
    fi
    sleep 0.2
done
if [[ "$applied" != *"$needle"* ]]; then
    echo "Timed out waiting for applied config; GET /config returned: ${applied:-none}" >&2
    exit 1
fi
echo "Applied config confirmed: revision 2, interval 200 ms."

count_readings() {
    local body
    body="$(request "http://$addr/readings")"
    printf '%s' "$body" | { grep -o '"temperature_centi_c"' || true; } | wc -l
}

before="$(count_readings)"
sleep 1.2
after="$(count_readings)"
delta=$((after - before))
if ((delta < 3)); then
    echo "Telemetry cadence did not switch to 200 ms: $delta readings in 1.2 s" >&2
    exit 1
fi
echo "Telemetry cadence at 200 ms confirmed ($delta readings in 1.2 s)."

stale="{\"node\":$node,\"revision\":1,\"interval_ms\":5000}"
request -H 'Content-Type: application/json' --data "$stale" "http://$addr/config" >/dev/null
sleep 0.6

applied="$(request "http://$addr/config")"
if [[ "$applied" != *"$needle"* ]]; then
    echo "Stale revision changed the reported applied config: $applied" >&2
    exit 1
fi
if [[ "$applied" == *'"revision":1'* || "$applied" == *'"interval_ms":5000'* ]]; then
    echo "Stale revision appeared as applied: $applied" >&2
    exit 1
fi

before="$(count_readings)"
sleep 1.2
after="$(count_readings)"
delta=$((after - before))
if ((delta < 3)); then
    echo "Stale revision changed node cadence: $delta readings in 1.2 s" >&2
    exit 1
fi

# A node keeps its settings in memory, so a restart puts it back on its default
# interval. The server must notice, stop reporting the settings as applied, and
# send them again. Settings requested while the node is off must arrive too.
node_pid="${pids[2]}"
stop_node() {
    kill "$node_pid"
    wait "$node_pid" 2>/dev/null || true
    unset 'pids[2]'
}
start_node() {
    start node bench/client.json5 env NIXY_RECORD_PREFIX="$1" "$bin_dir/node-sim"
    node_pid="$!"
    pids=("${pids[0]}" "${pids[1]}" "$node_pid")
}
wait_applied_by_node() {
    local line="Applied reporting config revision $1 with interval $2 ms"
    local shown="\"node\":$node,\"revision\":$1,\"interval_ms\":$2"
    local deadline=$((SECONDS + 30))
    while ((SECONDS < deadline)); do
        check_processes
        if grep -Fq "$line" "$logs/node.log" &&
            [[ "$(request "http://$addr/config")" == *"$shown"* ]]; then
            return 0
        fi
        sleep 0.2
    done
    echo "The restarted node did not get revision $1 back" >&2
    exit 1
}

# Longer than the time in which a confirmation may belong to the next boot.
sleep 10
stop_node
start_node 1
wait_applied_by_node 2 200
if ! grep -Fq 'Sent desired config again' "$logs/server.log"; then
    echo "The server did not send the settings again" >&2
    exit 1
fi
echo "Settings restored after a node restart."

stop_node
request -H 'Content-Type: application/json' \
    --data "{\"node\":$node,\"revision\":3,\"interval_ms\":300}" "http://$addr/config" >/dev/null
start_node 2
wait_applied_by_node 3 300
echo "Settings requested while the node was off were applied."

for limits in '"revision":4,"interval_ms":4294967295' '"revision":4294967295,"interval_ms":200'; do
    status="$(curl --noproxy '*' --silent --output /dev/null --write-out '%{http_code}' --max-time 2 \
        -H 'Content-Type: application/json' --data "{\"node\":$node,$limits}" "http://$addr/config")"
    if [[ "$status" != 400 ]]; then
        echo "POST /config accepted $limits: HTTP $status" >&2
        exit 1
    fi
done

echo "Config bench passed: applied, stale revision rejected, restored after a restart."
