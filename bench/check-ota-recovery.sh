#!/usr/bin/env bash
# Verifies that a rollout survives what a healthy device can go through: a
# download longer than the heartbeat timeout, an agent restart in the middle of
# that download, and an old failure that the restarted agent reports again.
set -euo pipefail
export LC_ALL=C

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
source bench/lib.sh
cargo build --locked --bins
bin_dir="${CARGO_TARGET_DIR:-target}/debug"
setup_logs
BENCH_LOGS=(gateway server agent1 agent2 agent3 fleet-status)
bench_exit_context="during the OTA recovery check"

fixtures=bench/fixtures/ota
trusted_keys="$fixtures/test-trusted-keys.json"
device=pi-gateway-01
target=pi-gateway
root="$logs/root"
heartbeat_timeout_ms=1000

fail() {
    printf '%s\n' "$*" >&2
    exit 1
}

# Waits until a named log file contains a fixed string.
wait_log() {
    local name="$1" needle="$2" deadline=$((SECONDS + ${3:-15}))
    until grep -Fq -- "$needle" "$logs/$name.log"; do
        check_processes
        ((SECONDS < deadline)) || fail "Timed out waiting for '$needle' in $name.log"
        sleep 0.05
    done
}

fleet() {
    curl --noproxy '*' --silent --show-error --fail-with-body --max-time 10 "$@"
}

# Uploads a package and rolls it out to the device; sets sha.
roll_out() {
    local file="$1" version="$2"
    sha="$(sha256sum "$file" | cut -d' ' -f1)"
    fleet -H 'Content-Type: application/octet-stream' --data-binary @"$file" \
        "http://$fleet_http/ota/packages" >/dev/null
    fleet -H 'Content-Type: application/json' --data \
        "{\"schema\":1,\"kind\":\"pi-os\",\"target\":\"$target\",\"version\":$version,\"sha256\":\"$sha\",\"devices\":[\"$device\"]}" \
        "http://$fleet_http/ota/rollouts" >/dev/null
}

start_agent() {
    start "$1" bench/client.json5 "$bin_dir/ota-agent" --root "$root" --state "$root/ota.db" \
        --device-id "$device" --target "$target" --trusted-keys "$trusted_keys" \
        --heartbeat-interval-ms 100 127.0.0.1:0
    agent_pid=$!
}

# Kills the agent the way a power cut would and stops tracking it.
kill_agent() {
    kill -9 "$agent_pid"
    wait "$agent_pid" 2>/dev/null || true
    unset 'pids[-1]'
}

start gateway bench/gateway.json5 "$bin_dir/edge-gateway" --spool "$logs/spool.db"
start server bench/client.json5 "$bin_dir/fleet-server" --db "$logs/fleet.db" \
    --ota-trusted-keys "$trusted_keys" --chunk-size 1024 \
    --heartbeat-timeout-ms "$heartbeat_timeout_ms" --heartbeat-sweep-ms 100 127.0.0.1:0
wait_log server "Fleet HTTP API listening on "
fleet_http="$(sed -n 's/^Fleet HTTP API listening on //p' "$logs/server.log")"

start_agent agent1
wait_log server "OTA heartbeat device=$device version=0 state=idle"

# v4 fails its health check: the rollout pauses and the failure is stored.
roll_out "$fixtures/pi-os-v4-bad-health.nixyota" 4
wait_log server "OTA rollout paused id=1 device=$device reason=rolled_back"

# v8 takes longer to download than the heartbeat timeout allows for silence.
mkdir -p "$logs/payload/bin"
printf '#!/bin/sh\nexit 0\n' >"$logs/payload/bin/healthcheck"
chmod 755 "$logs/payload/bin/healthcheck"
head -c 4000000 /dev/zero >"$logs/payload/data"
cargo xtask ota-package --kind pi-os --target "$target" --version 8 --label 0.8.0 \
    --key-file "$fixtures/test-seed.txt" --key-id 1 --payload-dir "$logs/payload" \
    --health-check bin/healthcheck --out "$logs/v8.nixyota" >/dev/null

# The agent restarts right after the rollout was created, so its first heartbeat
# reports the v4 failure again. That must not pause the v8 rollout.
kill_agent
roll_out "$logs/v8.nixyota" 8
start_agent agent2
wait_log agent2 "state=rolled_back detail=health_check_failed"
wait_log agent2 "OTA update offered version=8 sha256=$sha"

# Killed during the download, it must be offered the package again.
sleep 0.3
kill_agent
if grep -Fq "OTA package verified version=8" "$logs/agent2.log"; then
    fail "The download finished before the agent was killed: make the package larger"
fi
start_agent agent3
wait_log agent3 "OTA update offered version=8 sha256=$sha"
started="$(date +%s%N)"
wait_log agent3 "OTA activated version=8" 60
elapsed_ms=$((($(date +%s%N) - started) / 1000000))
((elapsed_ms > heartbeat_timeout_ms)) ||
    fail "The download took only $elapsed_ms ms: make the package larger"

wait_log server "OTA rollout completed id=2"
fleet "http://$fleet_http/ota/status" >"$logs/fleet-status.log"
if grep -Eq "^OTA rollout paused id=2|^OTA heartbeat stale" "$logs/server.log"; then
    fail "A healthy rollout was paused or its device was marked stale"
fi

echo "OTA recovery bench passed: old failure ignored, interrupted download offered again," \
    "$elapsed_ms ms update without a stale heartbeat"
