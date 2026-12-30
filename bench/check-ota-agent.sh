#!/usr/bin/env bash
# Verifies the ota-agent end to end against the fleet server and bench router:
# v1-v7 signed package lifecycle, tampered/wrong-target/version-conflict/
# downgrade rejections, bad-health rollback, kill -9 activation recovery,
# already_installed re-delivery, and fleet-server restart durability.
set -euo pipefail
export LC_ALL=C

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
source bench/lib.sh
cargo build --locked --bins
cargo build --locked -p ota-agent --example ota-query
bin_dir="${CARGO_TARGET_DIR:-target}/debug"
query_bin="$bin_dir/examples/ota-query"
setup_logs
BENCH_LOGS=(gateway server1 agent1 agent2 server2 upload rollout agent-status fleet-status ota-query)
bench_exit_context="during the OTA agent check"

fixtures=bench/fixtures/ota
trusted_keys="$fixtures/test-trusted-keys.json"
device_id=pi-gateway-01
target=pi-gateway
root="$logs/root"
state_db="$root/ota.db"
fleet_http=""
agent_http=""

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

fetch_agent_status() {
    request -o "$logs/agent-status.log" "http://$agent_http/api/status"
}

fetch_fleet_status() {
    request -o "$logs/fleet-status.log" "http://$fleet_http/ota/status"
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

agent_status_is() {
    fetch_agent_status && json_true "$logs/agent-status.log" "$1"
}

fleet_status_is() {
    fetch_fleet_status && json_true "$logs/fleet-status.log" "$1"
}

# Fails unless the root's current symlink points at releases/<want>.
require_current() {
    local want="$1" got
    got="$(readlink "$root/current" 2>/dev/null || true)"
    [[ "$got" == "releases/$want" ]] ||
        fail "current symlink points at '${got:-none}', expected releases/$want"
}

# Fails unless the root's previous symlink points at releases/<want>.
require_previous() {
    local want="$1" got
    got="$(readlink "$root/previous" 2>/dev/null || true)"
    [[ "$got" == "releases/$want" ]] ||
        fail "previous symlink points at '${got:-none}', expected releases/$want"
}

# SHA-256 of a file's bytes.
file_sha() {
    sha256sum "$1" | {
        read -r sha _
        printf '%s\n' "$sha"
    }
}

# Uploads one package fixture; sets upload_status, upload_body, upload_sha,
# upload_label, and upload_size.
upload_package() {
    local file="$1"
    upload_status="$(curl --noproxy '*' --silent --show-error --max-time 10 \
        -o "$logs/upload.log" -w '%{http_code}' \
        -H 'Content-Type: application/octet-stream' \
        --data-binary @"$file" "http://$fleet_http/ota/packages")"
    upload_body="$(<"$logs/upload.log")"
    upload_sha="$(sed -nE 's/.*"sha256":"([0-9a-f]{64})".*/\1/p' <<<"$upload_body" | sed -n '1p')"
    upload_label="$(sed -nE 's/.*"label":"([^"]*)".*/\1/p' <<<"$upload_body" | sed -n '1p')"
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

# Creates a single-device rollout for one package; sets rollout_id.
create_rollout() {
    local version="$1" sha="$2" rollout_target="$3"
    post_rollout "{\"schema\":1,\"kind\":\"pi-os\",\"target\":\"$rollout_target\",\"version\":$version,\"sha256\":\"$sha\",\"devices\":[\"$device_id\"]}"
    [[ "$rollout_status" == 201 ]] ||
        fail "POST /ota/rollouts version $version returned HTTP $rollout_status: $rollout_body"
    rollout_id="$(sed -nE 's/^\{"id":([0-9]+),.*/\1/p' <<<"$rollout_body" | sed -n '1p')"
    [[ -n "$rollout_id" ]] || fail "Rollout response has no id: $rollout_body"
}

# Builds a bench/device/ota begin request from package metadata.
begin_payload() {
    local sha="$1" version="$2" label="$3" size="$4" offer_target="${5:-$target}"
    printf '{"schema":1,"op":"begin","device_id":"%s","sha256":"%s","kind":"pi-os","target":"%s","version":%s,"label":"%s","size":%s}' \
        "$device_id" "$sha" "$offer_target" "$version" "$label" "$size"
}

# Sends one bench/device/ota query; stores the first reply in delivery_reply.
delivery_query() {
    delivery_reply="$(ZENOH_CONFIG=bench/client.json5 "$query_bin" bench/device/ota "$1" \
        2>"$logs/ota-query.log")" ||
        fail "bench/device/ota query failed: $(<"$logs/ota-query.log")"
    [[ -n "$delivery_reply" ]] || fail "bench/device/ota query returned no reply"
}

# Fails unless a bench/device/ota reply has the given outcome and reason.
require_delivery_reply() {
    local outcome="$1" reason="$2"
    printf '%s' "$delivery_reply" >"$logs/ota-query.log"
    json_expect "$logs/ota-query.log" "device reply outcome=$outcome reason=$reason" \
        "doc['schema'] == 1 and doc['outcome'] == '$outcome' and doc['reason'] == '$reason'"
}

start gateway bench/gateway.json5 "$bin_dir/edge-gateway" --spool "$logs/spool.db"
gateway_pid=$!
start server1 bench/client.json5 "$bin_dir/fleet-server" --db "$logs/fleet.db" \
    --ota-trusted-keys "$trusted_keys" --heartbeat-timeout-ms 2000 --heartbeat-sweep-ms 200 \
    127.0.0.1:0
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

start agent1 bench/client.json5 "$bin_dir/ota-agent" --root "$root" --state "$state_db" \
    --device-id "$device_id" --target "$target" --trusted-keys "$trusted_keys" \
    --heartbeat-interval-ms 100 127.0.0.1:0
agent_pid=$!

deadline=$((SECONDS + 20))
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$server_pid" fleet-server
    require_alive "$agent_pid" ota-agent
    agent_http="$(agent_addr agent1)"
    [[ -n "$agent_http" ]] && break
    sleep 0.05
done
[[ -n "$agent_http" ]] || fail "ota-agent did not report a listening address"

wait_log agent1 "OTA agent device=$device_id target=$target root=$root state=idle active_version=none"
wait_log server1 "OTA heartbeat device=$device_id version=0 state=idle"
wait_until 10 "agent status endpoint" fetch_agent_status
json_expect "$logs/agent-status.log" "initial agent status" \
    "doc['state'] == 'idle' and doc['active_version'] is None and doc['previous_version'] is None and doc['failed_version'] is None and doc['device_id'] == '$device_id' and doc['target'] == '$target' and doc['kind'] == 'pi-os'"

# v1: install and activate through a direct fleet rollout.
upload_ok pi-os-v1.nixyota 1 pi-gateway 0.1.0
sha1="$upload_sha"
label1="$upload_label"
size1="$upload_size"
wait_log server1 "OTA package stored sha256=$sha1 kind=pi-os target=pi-gateway version=1 label=0.1.0 size=$size1"

create_rollout 1 "$sha1" pi-gateway
rollout1="$rollout_id"
wait_log server1 "OTA rollout created id=$rollout1 version=1 sha256=$sha1 devices=1 canary=$device_id"

wait_log agent1 "OTA update offered version=1 sha256=$sha1"
wait_log agent1 "OTA package verified version=1 sha256=$sha1 kind=pi-os target=pi-gateway"
wait_log agent1 "OTA staged version=1 path=$root/releases/1"
wait_log agent1 "OTA activating version=1 previous=none"
wait_log agent1 "OTA health check passed version=1"
wait_log agent1 "OTA activated version=1 previous=none"
require_current 1
wait_until 10 "agent active version 1" agent_status_is \
    "doc['state'] == 'active' and doc['active_version'] == 1 and doc['active_sha256'] == '$sha1' and doc['previous_version'] is None and doc['failed_version'] is None and doc['last_update']['version'] == 1 and doc['last_update']['outcome'] == 'active'"
wait_log server1 "OTA heartbeat device=$device_id version=1 state=active"
wait_log server1 "OTA rollout completed id=$rollout1 version=1"
wait_until 10 "fleet rollout $rollout1 completed" fleet_status_is \
    "[r for r in doc['rollouts'] if r['id'] == $rollout1][0]['state'] == 'completed' and doc['devices'][0]['installed_version'] == 1 and doc['devices'][0]['state'] == 'active' and doc['devices'][0]['installed_sha256'] == '$sha1'"

# Tampered v2: the fleet rejects the upload and never stores it.
tampered_sha="$(file_sha "$fixtures/pi-os-v2-tampered.nixyota")"
upload_package "$fixtures/pi-os-v2-tampered.nixyota"
[[ "$upload_status" == 400 ]] ||
    fail "Tampered v2 upload returned HTTP $upload_status, expected 400: $upload_body"
json_expect "$logs/upload.log" "tampered v2 upload rejected" \
    "doc['schema'] == 1 and doc['error'] == 'invalid'"
if grep -Fq "OTA package stored sha256=$tampered_sha" "$logs/server1.log"; then
    fail "Tampered v2 package was stored in the fleet server"
fi
fetch_fleet_status || fail "GET /ota/status failed after tampered upload"
json_expect "$logs/fleet-status.log" "tampered v2 never stored" \
    "len(doc['packages']) == 1 and doc['packages'][0]['sha256'] == '$sha1' and all(p['sha256'] != '$tampered_sha' for p in doc['packages'])"

# v3 wrong-target: a valid package for another target is offered by a rollout
# with that target and rejected by the device without downloading chunks.
upload_ok pi-os-v3-wrong-target.nixyota 3 pi-gateway-02 0.3.0
sha3="$upload_sha"
size3="$upload_size"
wait_log server1 "OTA package stored sha256=$sha3 kind=pi-os target=pi-gateway-02 version=3 label=0.3.0 size=$size3"

create_rollout 3 "$sha3" pi-gateway-02
rollout3="$rollout_id"
wait_log server1 "OTA rollout created id=$rollout3 version=3 sha256=$sha3 devices=1 canary=$device_id"
wait_log agent1 "OTA update offered version=3 sha256=$sha3"
wait_log agent1 "OTA package rejected version=3 sha256=$sha3 reason=wrong_target"
if grep -Eq '^OTA (package verified|staged) version=3' "$logs/agent1.log"; then
    fail "Wrong-target v3 package was downloaded or staged"
fi
require_current 1
wait_until 10 "agent rejected v3 wrong_target" agent_status_is \
    "doc['state'] == 'failed' and doc['active_version'] == 1 and doc['failed_version'] is None and doc['last_update']['version'] == 3 and doc['last_update']['detail'] == 'rejected:wrong_target'"
wait_log server1 "OTA rollout paused id=$rollout3 device=$device_id reason=failed"
wait_until 10 "fleet rollout $rollout3 paused" fleet_status_is \
    "[r for r in doc['rollouts'] if r['id'] == $rollout3][0]['state'] == 'paused' and [r for r in doc['rollouts'] if r['id'] == $rollout3][0]['devices'][0]['state'] == 'failed' and [r for r in doc['rollouts'] if r['id'] == $rollout3][0]['devices'][0]['detail'] == 'rejected:wrong_target'"

# v4 bad-health: switches to releases/4, the health check exits 1, and the
# agent restores releases/1; the fleet pauses the rollout.
upload_ok pi-os-v4-bad-health.nixyota 4 pi-gateway 0.4.0
sha4="$upload_sha"
size4="$upload_size"
wait_log server1 "OTA package stored sha256=$sha4 kind=pi-os target=pi-gateway version=4 label=0.4.0 size=$size4"

create_rollout 4 "$sha4" pi-gateway
rollout4="$rollout_id"
wait_log server1 "OTA rollout created id=$rollout4 version=4 sha256=$sha4 devices=1 canary=$device_id"
wait_log agent1 "OTA activating version=4 previous=1"
wait_log agent1 "OTA health check failed version=4 exit=1"
wait_log agent1 "OTA rolled back version=4 previous=1 reason=health_check_failed"
require_current 1
wait_until 10 "agent rolled back to v1" agent_status_is \
    "doc['state'] == 'rolled_back' and doc['active_version'] == 1 and doc['active_sha256'] == '$sha1' and doc['failed_version'] == 4 and doc['last_update']['version'] == 4 and doc['last_update']['outcome'] == 'rolled_back' and doc['last_update']['detail'] == 'health_check_failed'"
wait_log server1 "OTA rollout paused id=$rollout4 device=$device_id reason=rolled_back"
wait_until 10 "fleet rollout $rollout4 paused" fleet_status_is \
    "[r for r in doc['rollouts'] if r['id'] == $rollout4][0]['state'] == 'paused' and [r for r in doc['rollouts'] if r['id'] == $rollout4][0]['devices'][0]['state'] == 'rolled_back' and [r for r in doc['rollouts'] if r['id'] == $rollout4][0]['devices'][0]['detail'] == 'health_check_failed'"

# v5: installs and activates.
upload_ok pi-os-v5.nixyota 5 pi-gateway 0.5.0
sha5="$upload_sha"
label5="$upload_label"
size5="$upload_size"
wait_log server1 "OTA package stored sha256=$sha5 kind=pi-os target=pi-gateway version=5 label=0.5.0 size=$size5"

create_rollout 5 "$sha5" pi-gateway
rollout5="$rollout_id"
wait_log server1 "OTA rollout created id=$rollout5 version=5 sha256=$sha5 devices=1 canary=$device_id"
wait_log agent1 "OTA activating version=5 previous=1"
wait_log agent1 "OTA health check passed version=5"
wait_log agent1 "OTA activated version=5 previous=1"
require_current 5
require_previous 1
wait_until 10 "agent active version 5" agent_status_is \
    "doc['state'] == 'active' and doc['active_version'] == 5 and doc['active_sha256'] == '$sha5' and doc['previous_version'] == 1 and doc['failed_version'] is None"
wait_log server1 "OTA rollout completed id=$rollout5 version=5"

# v5-other: same version, different bytes. The fleet never offers a version
# the device already reports, so the device floor is exercised directly on the
# bench/device/ota queryable; it must reject version_conflict.
upload_ok pi-os-v5-other.nixyota 5 pi-gateway 0.5.0-other
sha5o="$upload_sha"
label5o="$upload_label"
size5o="$upload_size"
delivery_query "$(begin_payload "$sha5o" 5 "$label5o" "$size5o")"
require_delivery_reply rejected version_conflict
wait_log agent1 "OTA package rejected version=5 sha256=$sha5o reason=version_conflict"
wait_log agent1 "OTA delivery begin device=$device_id version=5 sha256=$sha5o outcome=rejected reason=version_conflict"
require_current 5
wait_until 10 "refused v5-other begin left the state alone" agent_status_is \
    "doc['state'] == 'active' and doc['active_version'] == 5 and doc['failed_version'] is None"

# v6 slow-health: kill -9 after the activating log line, then restart with the
# same root and state; startup recovery must restore releases/5.
upload_ok pi-os-v6-slow-health.nixyota 6 pi-gateway 0.6.0
sha6="$upload_sha"
size6="$upload_size"
wait_log server1 "OTA package stored sha256=$sha6 kind=pi-os target=pi-gateway version=6 label=0.6.0 size=$size6"

create_rollout 6 "$sha6" pi-gateway
rollout6="$rollout_id"
wait_log server1 "OTA rollout created id=$rollout6 version=6 sha256=$sha6 devices=1 canary=$device_id"
wait_log agent1 "OTA activating version=6 previous=5"
kill -9 "$agent_pid" 2>/dev/null || true
wait "$agent_pid" 2>/dev/null || true

start agent2 bench/client.json5 "$bin_dir/ota-agent" --root "$root" --state "$state_db" \
    --device-id "$device_id" --target "$target" --trusted-keys "$trusted_keys" \
    --heartbeat-interval-ms 100 127.0.0.1:0
agent_pid=$!

wait_log agent2 "OTA recovered interrupted update version=6 previous=5"
wait_log agent2 "OTA agent device=$device_id target=$target root=$root state=rolled_back active_version=5"
deadline=$((SECONDS + 20))
agent_http=""
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$server_pid" fleet-server
    require_alive "$agent_pid" ota-agent
    agent_http="$(agent_addr agent2)"
    [[ -n "$agent_http" ]] && break
    sleep 0.05
done
[[ -n "$agent_http" ]] || fail "Restarted ota-agent did not report a listening address"
require_current 5
wait_until 10 "agent recovered to rolled_back v5" agent_status_is \
    "doc['state'] == 'rolled_back' and doc['active_version'] == 5 and doc['active_sha256'] == '$sha5' and doc['failed_version'] == 6 and doc['last_update']['version'] == 6 and doc['last_update']['outcome'] == 'rolled_back'"
wait_log_regex server1 "^OTA rollout paused id=$rollout6 device=$device_id reason=(rolled_back|heartbeat_stale)$"
wait_until 10 "fleet rollout $rollout6 paused after kill -9" fleet_status_is \
    "[r for r in doc['rollouts'] if r['id'] == $rollout6][0]['state'] == 'paused'"

# Replay v1: below the floor max(active=5, failed=6) -> downgrade.
delivery_query "$(begin_payload "$sha1" 1 "$label1" "$size1")"
require_delivery_reply rejected downgrade
wait_log agent2 "OTA package rejected version=1 sha256=$sha1 reason=downgrade"
wait_log agent2 "OTA delivery begin device=$device_id version=1 sha256=$sha1 outcome=rejected reason=downgrade"
require_current 5
wait_until 10 "refused v1 begin left the state alone" agent_status_is \
    "doc['state'] == 'rolled_back' and doc['active_version'] == 5 and doc['failed_version'] == 6 and doc['last_update']['version'] == 6"

# An unsigned begin for another target with the highest version must not raise
# the floor: v7 below still installs.
delivery_query "$(begin_payload "$sha1" 4294967295 "$label1" "$size1" pi-gateway-02)"
require_delivery_reply rejected wrong_target
wait_until 10 "refused begin left the floor alone" agent_status_is \
    "doc['state'] == 'rolled_back' and doc['failed_version'] == 6"

# Re-deliver v5: already active with the same bytes -> already_installed.
delivery_query "$(begin_payload "$sha5" 5 "$label5" "$size5")"
require_delivery_reply have ""
wait_log agent2 "OTA already installed version=5 sha256=$sha5"
wait_log agent2 "OTA delivery begin device=$device_id version=5 sha256=$sha5 outcome=have reason="
require_current 5
wait_until 10 "agent already_installed v5" agent_status_is \
    "doc['state'] == 'active' and doc['active_version'] == 5 and doc['active_sha256'] == '$sha5' and doc['last_update']['outcome'] == 'already_installed'"

# v7: installs above the floor and becomes active with previous 5.
upload_ok pi-os-v7.nixyota 7 pi-gateway 0.7.0
sha7="$upload_sha"
size7="$upload_size"
wait_log server1 "OTA package stored sha256=$sha7 kind=pi-os target=pi-gateway version=7 label=0.7.0 size=$size7"

create_rollout 7 "$sha7" pi-gateway
rollout7="$rollout_id"
wait_log server1 "OTA rollout created id=$rollout7 version=7 sha256=$sha7 devices=1 canary=$device_id"
wait_log agent2 "OTA activating version=7 previous=5"
wait_log agent2 "OTA health check passed version=7"
wait_log agent2 "OTA activated version=7 previous=5"
require_current 7
require_previous 5
wait_until 10 "agent active version 7" agent_status_is \
    "doc['state'] == 'active' and doc['active_version'] == 7 and doc['active_sha256'] == '$sha7' and doc['previous_version'] == 5 and doc['failed_version'] is None and doc['last_update']['version'] == 7 and doc['last_update']['outcome'] == 'active'"
wait_log server1 "OTA rollout completed id=$rollout7 version=7"

# Fleet restart with the same --db: packages, rollouts, and the device survive
# and the restarted agent converges on active version 7.
kill -9 "$server_pid" 2>/dev/null || true
wait "$server_pid" 2>/dev/null || true

start server2 bench/client.json5 "$bin_dir/fleet-server" --db "$logs/fleet.db" \
    --ota-trusted-keys "$trusted_keys" --heartbeat-timeout-ms 2000 --heartbeat-sweep-ms 200 \
    127.0.0.1:0
server_pid=$!

fleet_http=""
deadline=$((SECONDS + 20))
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$agent_pid" ota-agent
    require_alive "$server_pid" fleet-server
    fleet_http="$(server_addr server2)"
    [[ -n "$fleet_http" ]] && break
    sleep 0.05
done
[[ -n "$fleet_http" ]] || fail "Restarted fleet server did not report a listening address"

wait_log server2 "OTA heartbeat device=$device_id version=7 state=active" 20
wait_until 15 "fleet device online at version 7 after restart" fleet_status_is \
    "doc['enabled'] is True and len(doc['packages']) == 7 and len(doc['rollouts']) == 6 and len(doc['devices']) == 1 and doc['devices'][0]['device_id'] == '$device_id' and doc['devices'][0]['installed_version'] == 7 and doc['devices'][0]['installed_sha256'] == '$sha7' and doc['devices'][0]['state'] == 'active' and doc['devices'][0]['heartbeat'] == 'online'"
fetch_fleet_status || fail "GET /ota/status failed after fleet restart"
json_expect "$logs/fleet-status.log" "fleet packages survive restart" \
    "sorted((p['version'], p['sha256']) for p in doc['packages']) == sorted([(1, '$sha1'), (3, '$sha3'), (4, '$sha4'), (5, '$sha5'), (5, '$sha5o'), (6, '$sha6'), (7, '$sha7')])"
json_expect "$logs/fleet-status.log" "fleet rollouts survive restart" \
    "[(r['id'], r['version'], r['target'], r['state']) for r in doc['rollouts']] == [($rollout1, 1, 'pi-gateway', 'completed'), ($rollout3, 3, 'pi-gateway-02', 'paused'), ($rollout4, 4, 'pi-gateway', 'paused'), ($rollout5, 5, 'pi-gateway', 'completed'), ($rollout6, 6, 'pi-gateway', 'paused'), ($rollout7, 7, 'pi-gateway', 'completed')]"
json_expect "$logs/fleet-status.log" "rollout 3 records the wrong-target failure" \
    "[r for r in doc['rollouts'] if r['id'] == $rollout3][0]['devices'][0]['state'] == 'failed' and [r for r in doc['rollouts'] if r['id'] == $rollout3][0]['devices'][0]['detail'] == 'rejected:wrong_target'"
json_expect "$logs/fleet-status.log" "rollout 4 records the rollback" \
    "[r for r in doc['rollouts'] if r['id'] == $rollout4][0]['devices'][0]['state'] == 'rolled_back' and [r for r in doc['rollouts'] if r['id'] == $rollout4][0]['devices'][0]['detail'] == 'health_check_failed'"
wait_until 10 "agent final active version 7" agent_status_is \
    "doc['state'] == 'active' and doc['active_version'] == 7 and doc['previous_version'] == 5 and doc['failed_version'] is None and doc['last_update']['version'] == 7 and doc['last_update']['outcome'] == 'active'"

echo "OTA agent bench passed: v1-v7 lifecycle, tamper/wrong-target/downgrade/version-conflict rejected, bad-health rolled back, kill -9 activation recovered, restart durable, 0 bypasses"
