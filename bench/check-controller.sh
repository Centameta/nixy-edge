#!/usr/bin/env bash
set -euo pipefail

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
bin_dir="${CARGO_TARGET_DIR:-target}/debug"
sim=http://127.0.0.1:8081
dashboard=http://127.0.0.1:8082

log="$(mktemp)"
"$bin_dir/bench-controller" >"$log" 2>&1 &
controller=$!
cleanup() {
    local status=$?
    kill -INT "$controller" 2>/dev/null || true
    wait "$controller" || true
    if ((status != 0)); then
        cat "$log" >&2
    fi
    rm -f -- "$log"
}
trap cleanup EXIT

request() {
    curl --noproxy '*' -fsS --max-time 2 "$@"
}

wait_for() {
    local url="$1" needle="$2" response deadline=$((SECONDS + 15))
    while ((SECONDS < deadline)); do
        if response="$(request -i "$url" 2>/dev/null)" && [[ "$response" == *"$needle"* ]]; then
            return
        fi
        sleep .2
    done
    printf 'Timed out waiting for %s at %s\n' "$needle" "$url" >&2
    return 1
}

power() {
    request -H "Origin: $sim" -H 'Content-Type: application/json' \
        --data "{\"on\":$2}" "$sim/api/components/$1/power"
}

pid_of() {
    local response
    response="$(power "$1" true)"
    [[ "$response" =~ \"pid\":([0-9]+) ]] || { echo "No PID for $1: $response" >&2; return 1; }
    printf '%s\n' "${BASH_REMATCH[1]}"
}

deadline=$((SECONDS + 15))
until grep -Fxq "Simulator: $sim/simulator" "$log"; do
    if ! kill -0 "$controller" 2>/dev/null || ((SECONDS >= deadline)); then
        echo "The test controller did not start. Stop any running managed bench first." >&2
        exit 1
    fi
    sleep .2
done
wait_for "$sim/api/components" '"state":"off"'
wait_for "$sim/simulator" '<title>Nixy Edge Dashboard</title>'
redirect="$(request -o /dev/null -w '%{http_code} %{redirect_url}' "$sim/dashboard")"
[[ "$redirect" == "307 $dashboard/" ]] || { echo "Unexpected dashboard redirect: $redirect" >&2; exit 1; }
for origin in 'http://example.test' null; do
    code="$(curl --noproxy '*' -sS -o /dev/null -w '%{http_code}' --max-time 2 \
        -H "Origin: $origin" -H 'Content-Type: application/json' \
        --data '{"on":true}' "$sim/api/components/node/power")"
    [[ "$code" == 403 ]] || { echo "Unexpected status for untrusted origin: $code" >&2; exit 1; }
done

node="$(pid_of node)"
gateway="$(pid_of gateway)"
server="$(pid_of server)"
wait_for "$dashboard/readings" 'x-telemetry-status: live'

off="$(power server false)"
[[ "$off" == *'"state":"off"'* ]]
if request "$dashboard/readings" >/dev/null 2>&1; then
    echo "Dashboard API still responding after fleet server OFF" >&2
    exit 1
fi
wait_for "$sim/simulator" '<title>Nixy Edge Dashboard</title>'
[[ "$node" == "$(pid_of node)" && "$gateway" == "$(pid_of gateway)" ]]
new_server="$(pid_of server)"
[[ "$server" != "$new_server" ]]
wait_for "$dashboard/readings" 'x-telemetry-status: live'

for device in node gateway; do
    before="$(pid_of "$device")"
    off="$(power "$device" false)"
    [[ "$off" == *'"state":"off"'* ]]
    wait_for "$dashboard/readings" 'x-telemetry-status: stale'
    retained="$(request "$dashboard/readings")"
    if [[ "$retained" != *'"temperature_centi_c":'* ]]; then
        echo "No readings retained after $device stopped: $retained" >&2
        exit 1
    fi
    [[ "$before" != "$(pid_of "$device")" ]]
    wait_for "$dashboard/readings" 'x-telemetry-status: live'
done

echo "Controller bench passed: all devices stopped and recovered independently."
