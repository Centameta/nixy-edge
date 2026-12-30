#!/usr/bin/env bash
# Verifies canary-gated OTA rollouts across two ota-agent devices on the bench
# router: the canary is offered first and the follower only after the canary
# reports active, the rollout completes, a failed health check pauses the
# rollout without offering the follower, a stopped device logs a stale
# heartbeat and pauses its rollout, restarting it logs recovery, and a
# fleet-server restart with the same --db keeps state and agents continue.
set -euo pipefail
export LC_ALL=C

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
source bench/lib.sh
cargo build --locked --bins
bin_dir="${CARGO_TARGET_DIR:-target}/debug"
setup_logs
BENCH_LOGS=(gateway server1 agent1 agent2 agent2b server2 fleet-status)
bench_exit_context="during the OTA rollout check"

fixtures=bench/fixtures/ota
trusted_keys="$fixtures/test-trusted-keys.json"
canary=pi-gateway-01
follower=pi-gateway-02
target=pi-gateway
root1="$logs/root1"
root2="$logs/root2"
state1="$root1/ota.db"
state2="$root2/ota.db"
fleet_http=""
agent1_http=""
agent2_http=""

fail() {
    printf '%s\n' "$*" >&2
    exit 1
}

require_alive() {
    local pid="$1" name="$2"
    if ! kill -0 "$pid" 2>/dev/null; then
        fail "Bench process $name ($pid) exited $bench_exit_context"
    fi
}

# Prints the fleet HTTP address reported in a named server log.
server_addr() {
    sed -n 's/^Fleet HTTP API listening on //p' "$logs/$1.log"
}

# Prints the agent HTTP address reported in a named agent log.
agent_addr() {
    sed -n 's/^OTA agent HTTP API listening on //p' "$logs/$1.log"
}

# Waits until a fixed string appears in a named log file.
wait_log() {
    local name="$1" needle="$2" timeout="${3:-15}" deadline
    deadline=$((SECONDS + timeout))
    while ((SECONDS < deadline)); do
        if grep -Fq -- "$needle" "$logs/$name.log"; then
            return 0
        fi
        sleep 0.05
    done
    fail "Timed out waiting for '$needle' in $logs/$name.log"
}

# Waits until an extended regular expression matches a named log file.
wait_log_regex() {
    local name="$1" pattern="$2" timeout="${3:-15}" deadline
    deadline=$((SECONDS + timeout))
    while ((SECONDS < deadline)); do
        if grep -Eq -- "$pattern" "$logs/$name.log"; then
            return 0
        fi
        sleep 0.05
    done
    fail "Timed out waiting for /$pattern/ in $logs/$name.log"
}

# Runs a command until it succeeds, failing after the timeout.
wait_until() {
    local timeout="$1" description="$2" deadline
    shift 2
    deadline=$((SECONDS + timeout))
    until "$@"; do
        if ((SECONDS >= deadline)); then
            fail "Timed out waiting for $description"
        fi
        sleep 0.05
    done
}

# Prints the 1-based line number of the first matching line in a named log.
first_line() {
    local name="$1" needle="$2"
    { grep -Fn -- "$needle" "$logs/$name.log" || true; } | sed -n '1s/:.*//p'
}

fetch_fleet_status() {
    request -o "$logs/fleet-status.log" "http://$fleet_http/ota/status"
}

fetch_agent1_status() {
    request -o "$logs/agent1-status.log" "http://$agent1_http/api/status"
}

fetch_agent2_status() {
    request -o "$logs/agent2-status.log" "http://$agent2_http/api/status"
}

# Exits 0 when the Python expression (over `doc`) is true for a JSON file.
json_true() {
    python3 - "$1" "$2" <<'PY'
import json
import sys

doc = json.load(open(sys.argv[1]))
safe = {
    "all": all,
    "any": any,
    "int": int,
    "isinstance": isinstance,
    "len": len,
    "list": list,
    "sorted": sorted,
    "str": str,
}
if not eval(sys.argv[2], {"__builtins__": safe, "doc": doc}):
    sys.exit(1)
PY
}

# Fails loudly unless the Python expression holds for a JSON file.
json_expect() {
    local file="$1" description="$2" expression="$3"
    json_true "$file" "$expression" || fail "Unexpected JSON in $file: $description"
}

agent1_status_is() {
    fetch_agent1_status && json_true "$logs/agent1-status.log" "$1"
}

agent2_status_is() {
    fetch_agent2_status && json_true "$logs/agent2-status.log" "$1"
}

fleet_status_is() {
    fetch_fleet_status && json_true "$logs/fleet-status.log" "$1"
}

# Fails unless the root's current symlink points at releases/<want>.
require_current() {
    local root="$1" want="$2" got
    got="$(readlink "$root/current" 2>/dev/null || true)"
    [[ "$got" == "releases/$want" ]] ||
        fail "current symlink in $root points at '${got:-none}', expected releases/$want"
}

# Uploads one package fixture; sets upload_status, upload_body, upload_sha,
# and upload_size.
upload_package() {
    local file="$1"
    upload_status="$(curl --noproxy '*' --silent --show-error --max-time 10 \
        -o "$logs/upload.log" -w '%{http_code}' \
        -H 'Content-Type: application/octet-stream' \
        --data-binary @"$file" "http://$fleet_http/ota/packages")"
    upload_body="$(<"$logs/upload.log")"
    upload_sha="$(sed -nE 's/.*"sha256":"([0-9a-f]{64})".*/\1/p' <<<"$upload_body" | sed -n '1p')"
    upload_size="$(wc -c <"$file" | tr -d '[:space:]')"
}

# Uploads a fixture and requires HTTP 201 with the expected manifest fields.
upload_ok() {
    local fixture="$1" version="$2" expected_target="$3" expected_label="$4"
    upload_package "$fixtures/$fixture"
    [[ "$upload_status" == 201 ]] ||
        fail "POST /ota/packages $fixture returned HTTP $upload_status: $upload_body"
    json_expect "$logs/upload.log" "$fixture upload metadata" \
        "doc['schema'] == 1 and doc['kind'] == 'pi-os' and doc['version'] == $version and doc['target'] == '$expected_target' and doc['label'] == '$expected_label' and len(doc['sha256']) == 64"
    [[ -n "$upload_sha" ]] || fail "Upload response for $fixture has no sha256: $upload_body"
}

# Posts a rollout request; sets rollout_status and rollout_body.
post_rollout() {
    rollout_status="$(curl --noproxy '*' --silent --show-error --max-time 10 \
        -o "$logs/rollout.log" -w '%{http_code}' \
        -H 'Content-Type: application/json' \
        --data "$1" "http://$fleet_http/ota/rollouts")"
    rollout_body="$(<"$logs/rollout.log")"
}

# Creates a rollout for one package and JSON device list; sets rollout_id.
create_rollout() {
    local version="$1" sha="$2" rollout_target="$3" devices_json="$4"
    post_rollout "{\"schema\":1,\"kind\":\"pi-os\",\"target\":\"$rollout_target\",\"version\":$version,\"sha256\":\"$sha\",\"devices\":$devices_json}"
    [[ "$rollout_status" == 201 ]] ||
        fail "POST /ota/rollouts version $version returned HTTP $rollout_status: $rollout_body"
    rollout_id="$(sed -nE 's/^\{"id":([0-9]+),.*/\1/p' <<<"$rollout_body" | sed -n '1p')"
    [[ -n "$rollout_id" ]] || fail "Rollout response has no id: $rollout_body"
}

# Start the bench router, the fleet server, and both ota-agent devices.
start gateway bench/gateway.json5 "$bin_dir/edge-gateway" --spool "$logs/spool.db"
gateway_pid=$!
start server1 bench/client.json5 "$bin_dir/fleet-server" --db "$logs/fleet.db" \
    --ota-trusted-keys "$trusted_keys" --chunk-size 1024 \
    --heartbeat-timeout-ms 2000 --heartbeat-sweep-ms 200 127.0.0.1:0
server_pid=$!

deadline=$((SECONDS + 20))
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$server_pid" fleet-server
    fleet_http="$(server_addr server1)"
    [[ -n "$fleet_http" ]] && break
    sleep 0.05
done
[[ -n "$fleet_http" ]] || fail "Fleet server did not report a listening address"

wait_until 10 "fleet OTA status" fetch_fleet_status
json_expect "$logs/fleet-status.log" "fleet OTA enabled with empty state" \
    "doc['enabled'] is True and doc['packages'] == [] and doc['devices'] == [] and doc['rollouts'] == []"

start agent1 bench/client.json5 "$bin_dir/ota-agent" --root "$root1" --state "$state1" \
    --device-id "$canary" --target "$target" --trusted-keys "$trusted_keys" \
    --heartbeat-interval-ms 100 127.0.0.1:0
agent1_pid=$!
start agent2 bench/client.json5 "$bin_dir/ota-agent" --root "$root2" --state "$state2" \
    --device-id "$follower" --target "$target" --trusted-keys "$trusted_keys" \
    --heartbeat-interval-ms 100 127.0.0.1:0
agent2_pid=$!

deadline=$((SECONDS + 20))
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$server_pid" fleet-server
    require_alive "$agent1_pid" ota-agent
    require_alive "$agent2_pid" ota-agent
    agent1_http="$(agent_addr agent1)"
    agent2_http="$(agent_addr agent2)"
    [[ -n "$agent1_http" && -n "$agent2_http" ]] && break
    sleep 0.05
done
[[ -n "$agent1_http" ]] || fail "Canary ota-agent did not report a listening address"
[[ -n "$agent2_http" ]] || fail "Follower ota-agent did not report a listening address"

wait_log agent1 "OTA agent device=$canary target=$target root=$root1 state=idle active_version=none"
wait_log agent2 "OTA agent device=$follower target=$target root=$root2 state=idle active_version=none"
wait_log server1 "OTA heartbeat device=$canary version=0 state=idle"
wait_log server1 "OTA heartbeat device=$follower version=0 state=idle"
wait_until 10 "both devices online" fleet_status_is \
    "doc['enabled'] is True and [(d['device_id'], d['installed_version'], d['state'], d['heartbeat']) for d in doc['devices']] == [('$canary', 0, 'idle', 'online'), ('$follower', 0, 'idle', 'online')]"

# v1: a two-device rollout offers the canary first; the follower is offered
# only after the canary reports active, then installs and completes it.
upload_ok pi-os-v1.nixyota 1 pi-gateway 0.1.0
sha1="$upload_sha"
size1="$upload_size"
wait_log server1 "OTA package stored sha256=$sha1 kind=pi-os target=pi-gateway version=1 label=0.1.0 size=$size1"

create_rollout 1 "$sha1" pi-gateway "[\"$canary\",\"$follower\"]"
rollout1="$rollout_id"
json_expect "$logs/rollout.log" "rollout $rollout1 starts in_progress with canary $canary" \
    "doc['id'] == $rollout1 and doc['version'] == 1 and doc['sha256'] == '$sha1' and doc['state'] == 'in_progress' and doc['canary'] == '$canary' and [(d['device_id'], d['position'], d['state']) for d in doc['devices']] == [('$canary', 0, 'pending'), ('$follower', 1, 'pending')]"
wait_log server1 "OTA rollout created id=$rollout1 version=1 sha256=$sha1 devices=2 canary=$canary"

wait_log server1 "OTA update offered device=$canary version=1 sha256=$sha1"
wait_log agent1 "OTA update offered version=1 sha256=$sha1"
wait_log agent1 "OTA package verified version=1 sha256=$sha1 kind=pi-os target=$target"
wait_log agent1 "OTA staged version=1 path=$root1/releases/1"
wait_log agent1 "OTA activating version=1 previous=none"
wait_log agent1 "OTA health check passed version=1"
wait_log agent1 "OTA activated version=1 previous=none"
require_current "$root1" 1
wait_until 10 "canary active version 1" agent1_status_is \
    "doc['state'] == 'active' and doc['active_version'] == 1 and doc['active_sha256'] == '$sha1' and doc['previous_version'] is None and doc['failed_version'] is None and doc['last_update']['version'] == 1 and doc['last_update']['outcome'] == 'active'"
wait_log server1 "OTA heartbeat device=$canary version=1 state=active"

wait_log server1 "OTA update offered device=$follower version=1 sha256=$sha1"
wait_log agent2 "OTA update offered version=1 sha256=$sha1"
wait_log agent2 "OTA activating version=1 previous=none"
wait_log agent2 "OTA health check passed version=1"
wait_log agent2 "OTA activated version=1 previous=none"
require_current "$root2" 1
wait_until 10 "follower active version 1" agent2_status_is \
    "doc['state'] == 'active' and doc['active_version'] == 1 and doc['active_sha256'] == '$sha1' and doc['previous_version'] is None and doc['failed_version'] is None and doc['last_update']['version'] == 1 and doc['last_update']['outcome'] == 'active'"
wait_log server1 "OTA heartbeat device=$follower version=1 state=active"
wait_log server1 "OTA rollout completed id=$rollout1 version=1"
wait_until 10 "fleet rollout $rollout1 completed" fleet_status_is \
    "[r for r in doc['rollouts'] if r['id'] == $rollout1][0]['state'] == 'completed' and [(d['device_id'], d['state']) for d in [r for r in doc['rollouts'] if r['id'] == $rollout1][0]['devices']] == [('$canary', 'active'), ('$follower', 'active')] and [(d['device_id'], d['installed_version'], d['installed_sha256']) for d in doc['devices']] == [('$canary', 1, '$sha1'), ('$follower', 1, '$sha1')]"

# Canary gating: the follower is offered version 1 only after the canary's
# offer and only after the canary reported active at version 1.
canary_offer_line="$(first_line server1 "OTA update offered device=$canary version=1 sha256=$sha1")"
follower_offer_line="$(first_line server1 "OTA update offered device=$follower version=1 sha256=$sha1")"
canary_active_line="$(first_line server1 "OTA heartbeat device=$canary version=1 state=active")"
[[ -n "$canary_offer_line" ]] || fail "Canary $canary was never offered version 1"
[[ -n "$follower_offer_line" ]] || fail "Follower $follower was never offered version 1"
[[ -n "$canary_active_line" ]] || fail "Canary $canary never reported active version 1"
((canary_offer_line < follower_offer_line)) ||
    fail "Follower $follower was offered version 1 before canary $canary (line $follower_offer_line vs $canary_offer_line)"
((canary_active_line < follower_offer_line)) ||
    fail "Follower $follower was offered version 1 before canary $canary reported active (line $follower_offer_line vs $canary_active_line)"

# v4 bad-health: the canary is offered v4, fails its health check, rolls back
# to v1, and the rollout pauses without ever offering v4 to the follower.
upload_ok pi-os-v4-bad-health.nixyota 4 pi-gateway 0.4.0
sha4="$upload_sha"
size4="$upload_size"
wait_log server1 "OTA package stored sha256=$sha4 kind=pi-os target=pi-gateway version=4 label=0.4.0 size=$size4"

create_rollout 4 "$sha4" pi-gateway "[\"$canary\",\"$follower\"]"
rollout4="$rollout_id"
json_expect "$logs/rollout.log" "rollout $rollout4 starts in_progress with canary $canary" \
    "doc['id'] == $rollout4 and doc['version'] == 4 and doc['sha256'] == '$sha4' and doc['state'] == 'in_progress' and doc['canary'] == '$canary' and [(d['device_id'], d['state']) for d in doc['devices']] == [('$canary', 'pending'), ('$follower', 'pending')]"
wait_log server1 "OTA rollout created id=$rollout4 version=4 sha256=$sha4 devices=2 canary=$canary"

wait_log server1 "OTA update offered device=$canary version=4 sha256=$sha4"
wait_log agent1 "OTA activating version=4 previous=1"
wait_log agent1 "OTA health check failed version=4 exit=1"
wait_log agent1 "OTA rolled back version=4 previous=1 reason=health_check_failed"
require_current "$root1" 1
wait_until 10 "canary rolled back to v1" agent1_status_is \
    "doc['state'] == 'rolled_back' and doc['active_version'] == 1 and doc['active_sha256'] == '$sha1' and doc['failed_version'] == 4 and doc['last_update']['version'] == 4 and doc['last_update']['outcome'] == 'rolled_back' and doc['last_update']['detail'] == 'health_check_failed'"
wait_log server1 "OTA heartbeat device=$canary version=1 state=rolled_back"
wait_log server1 "OTA rollout paused id=$rollout4 device=$canary reason=rolled_back"
wait_until 10 "fleet rollout $rollout4 paused" fleet_status_is \
    "[r for r in doc['rollouts'] if r['id'] == $rollout4][0]['state'] == 'paused' and [(d['device_id'], d['state'], d['detail']) for d in [r for r in doc['rollouts'] if r['id'] == $rollout4][0]['devices']] == [('$canary', 'rolled_back', 'health_check_failed'), ('$follower', 'pending', '')]"
if grep -Fq "OTA update offered device=$follower version=4" "$logs/server1.log"; then
    fail "Follower $follower was offered v4 after the canary's failed health check"
fi
if grep -Fq "OTA update offered version=4" "$logs/agent2.log"; then
    fail "Follower agent received a v4 offer after the canary's failed health check"
fi
require_current "$root2" 1

# v5: stop the follower, create a rollout for it, and require the stale
# heartbeat alert and a rollout paused with reason=heartbeat_stale.
upload_ok pi-os-v5.nixyota 5 pi-gateway 0.5.0
sha5="$upload_sha"
size5="$upload_size"
wait_log server1 "OTA package stored sha256=$sha5 kind=pi-os target=pi-gateway version=5 label=0.5.0 size=$size5"

kill -9 "$agent2_pid" 2>/dev/null || true
wait "$agent2_pid" 2>/dev/null || true

create_rollout 5 "$sha5" pi-gateway "[\"$follower\"]"
rollout5="$rollout_id"
json_expect "$logs/rollout.log" "rollout $rollout5 starts in_progress for $follower" \
    "doc['id'] == $rollout5 and doc['version'] == 5 and doc['sha256'] == '$sha5' and doc['state'] == 'in_progress' and doc['canary'] == '$follower' and [(d['device_id'], d['state']) for d in doc['devices']] == [('$follower', 'pending')]"
wait_log server1 "OTA rollout created id=$rollout5 version=5 sha256=$sha5 devices=1 canary=$follower"

wait_log_regex server1 "^OTA heartbeat stale device=$follower age_ms=[0-9]+$" 10
wait_log server1 "OTA rollout paused id=$rollout5 device=$follower reason=heartbeat_stale" 10
wait_until 10 "fleet rollout $rollout5 paused on stale heartbeat" fleet_status_is \
    "[r for r in doc['rollouts'] if r['id'] == $rollout5][0]['state'] == 'paused' and [d for d in doc['devices'] if d['device_id'] == '$follower'][0]['heartbeat'] == 'stale' and [(d['device_id'], d['state'], d['detail']) for d in [r for r in doc['rollouts'] if r['id'] == $rollout5][0]['devices']] == [('$follower', 'pending', 'heartbeat_stale')]"

# Restart the follower with the same root and state: the fleet logs the
# heartbeat recovery and keeps the paused rollout paused.
start agent2b bench/client.json5 "$bin_dir/ota-agent" --root "$root2" --state "$state2" \
    --device-id "$follower" --target "$target" --trusted-keys "$trusted_keys" \
    --heartbeat-interval-ms 100 127.0.0.1:0
agent2_pid=$!

deadline=$((SECONDS + 20))
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$server_pid" fleet-server
    require_alive "$agent1_pid" ota-agent
    require_alive "$agent2_pid" ota-agent
    agent2_http="$(agent_addr agent2b)"
    [[ -n "$agent2_http" ]] && break
    sleep 0.05
done
[[ -n "$agent2_http" ]] || fail "Restarted follower ota-agent did not report a listening address"

wait_log agent2b "OTA agent device=$follower target=$target root=$root2 state=active active_version=1"
wait_log server1 "OTA heartbeat device=$follower version=1 state=active"
wait_log server1 "OTA heartbeat recovered device=$follower"
wait_until 10 "restarted follower active version 1" agent2_status_is \
    "doc['state'] == 'active' and doc['active_version'] == 1 and doc['active_sha256'] == '$sha1' and doc['failed_version'] is None"
wait_until 10 "fleet sees follower recovered" fleet_status_is \
    "[d for d in doc['devices'] if d['device_id'] == '$follower'][0]['heartbeat'] == 'online' and [d for d in doc['devices'] if d['device_id'] == '$follower'][0]['state'] == 'active' and [d for d in doc['devices'] if d['device_id'] == '$follower'][0]['installed_version'] == 1 and [r for r in doc['rollouts'] if r['id'] == $rollout5][0]['state'] == 'paused'"

stale_before_recovery="$(awk -v device="$follower" '
    index($0, "OTA heartbeat recovered device=" device) == 1 { exit }
    $0 ~ ("^OTA heartbeat stale device=" device " age_ms=[0-9]+$") { count++ }
    END { print count + 0 }
' "$logs/server1.log")"
[[ "$stale_before_recovery" == 1 ]] ||
    fail "Expected exactly one stale heartbeat log for $follower before recovery, got $stale_before_recovery"

if grep -Fq "OTA update offered device=$follower version=5" "$logs/server1.log"; then
    fail "Paused rollout offered v5 to $follower"
fi
if grep -Fq "OTA update offered device=$canary version=5" "$logs/server1.log"; then
    fail "Rollout for $follower offered v5 to $canary"
fi

# Fleet-server restart with the same --db keeps packages, rollouts, and
# devices, and both agents continue heartbeating.
kill -9 "$server_pid" 2>/dev/null || true
wait "$server_pid" 2>/dev/null || true

start server2 bench/client.json5 "$bin_dir/fleet-server" --db "$logs/fleet.db" \
    --ota-trusted-keys "$trusted_keys" --chunk-size 1024 \
    --heartbeat-timeout-ms 2000 --heartbeat-sweep-ms 200 127.0.0.1:0
server_pid=$!

fleet_http=""
deadline=$((SECONDS + 20))
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$agent1_pid" ota-agent
    require_alive "$agent2_pid" ota-agent
    require_alive "$server_pid" fleet-server
    fleet_http="$(server_addr server2)"
    [[ -n "$fleet_http" ]] && break
    sleep 0.05
done
[[ -n "$fleet_http" ]] || fail "Restarted fleet server did not report a listening address"

wait_log server2 "OTA heartbeat device=$canary version=1 state=active" 20
wait_log server2 "OTA heartbeat device=$follower version=1 state=active" 20
wait_until 15 "fleet state survives restart" fleet_status_is \
    "doc['enabled'] is True and len(doc['packages']) == 3 and len(doc['rollouts']) == 3 and [(d['device_id'], d['installed_version'], d['installed_sha256'], d['state'], d['heartbeat']) for d in doc['devices']] == [('$canary', 1, '$sha1', 'active', 'online'), ('$follower', 1, '$sha1', 'active', 'online')]"

fetch_fleet_status || fail "GET /ota/status failed after fleet restart"
json_expect "$logs/fleet-status.log" "fleet packages survive restart" \
    "sorted((p['version'], p['sha256'], p['target'], p['label'], p['size']) for p in doc['packages']) == sorted([(1, '$sha1', 'pi-gateway', '0.1.0', $size1), (4, '$sha4', 'pi-gateway', '0.4.0', $size4), (5, '$sha5', 'pi-gateway', '0.5.0', $size5)])"
json_expect "$logs/fleet-status.log" "fleet rollouts survive restart" \
    "[(r['id'], r['version'], r['sha256'], r['target'], r['state'], r['canary']) for r in doc['rollouts']] == [($rollout1, 1, '$sha1', 'pi-gateway', 'completed', '$canary'), ($rollout4, 4, '$sha4', 'pi-gateway', 'paused', '$canary'), ($rollout5, 5, '$sha5', 'pi-gateway', 'paused', '$follower')]"
json_expect "$logs/fleet-status.log" "completed rollout $rollout1 keeps both devices active" \
    "[(d['device_id'], d['state']) for d in [r for r in doc['rollouts'] if r['id'] == $rollout1][0]['devices']] == [('$canary', 'active'), ('$follower', 'active')]"
json_expect "$logs/fleet-status.log" "failed-health rollout $rollout4 keeps the rollback and pending follower" \
    "[(d['device_id'], d['state'], d['detail']) for d in [r for r in doc['rollouts'] if r['id'] == $rollout4][0]['devices']] == [('$canary', 'rolled_back', 'health_check_failed'), ('$follower', 'pending', '')]"
json_expect "$logs/fleet-status.log" "stale-heartbeat rollout $rollout5 stays paused" \
    "[(d['device_id'], d['state'], d['detail']) for d in [r for r in doc['rollouts'] if r['id'] == $rollout5][0]['devices']] == [('$follower', 'pending', 'heartbeat_stale')]"

if grep -Fq "OTA update offered device=$follower version=5" "$logs/server2.log"; then
    fail "Paused rollout offered v5 to $follower after fleet restart"
fi
if grep -Fq "OTA update offered version=5" "$logs/agent2b.log"; then
    fail "Restarted follower agent received a v5 offer"
fi
wait_until 10 "canary continues after fleet restart" agent1_status_is \
    "doc['state'] == 'rolled_back' and doc['active_version'] == 1 and doc['active_sha256'] == '$sha1' and doc['failed_version'] == 4 and doc['last_update']['version'] == 4 and doc['last_update']['outcome'] == 'rolled_back'"
wait_until 10 "follower continues after fleet restart" agent2_status_is \
    "doc['state'] == 'active' and doc['active_version'] == 1 and doc['active_sha256'] == '$sha1' and doc['failed_version'] is None"

# The follower is back, so its paused rollout can go on; the rollout whose
# package failed can only be ended.
fleet_http="$(server_addr server2)"
change_rollout() {
    curl --noproxy '*' --silent --show-error --max-time 10 -X POST -o "$logs/rollout.log" \
        -w '%{http_code}' "http://$fleet_http/ota/rollouts/$1/$2"
}
status="$(change_rollout "$rollout5" resume)"
[[ "$status" == 200 ]] || fail "Resuming rollout $rollout5 returned HTTP $status: $(<"$logs/rollout.log")"
wait_log server2 "OTA rollout completed id=$rollout5 version=5" 20
status="$(change_rollout "$rollout4" cancel)"
[[ "$status" == 200 ]] || fail "Cancelling rollout $rollout4 returned HTTP $status: $(<"$logs/rollout.log")"
status="$(change_rollout "$rollout4" resume)"
[[ "$status" == 409 ]] || fail "Resuming a cancelled rollout returned HTTP $status"

echo "OTA rollout bench passed: canary gated, rollout completed, failed health paused, stale heartbeat alerted and paused, fleet restart durable, resumed after the device returned, 0 bypasses"
