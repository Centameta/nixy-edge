#!/usr/bin/env bash
# Verifies mobile-assisted OTA delivery end to end: the phone caches signed
# packages, delivers them to the Pi's ota-agent over bench/device/ota while
# the fleet uplink is down, records a delivery only after the Pi's commit
# reply, keeps pending and unreported deliveries across kill -9 restarts,
# reports delivery_ack once the fleet server returns, rolls back bad-health
# v4 to v1, installs v5, and rejects tampered uploads and unknown sha
# deliveries.
set -euo pipefail
export LC_ALL=C

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
source bench/lib.sh
dist=apps/mobile-ui/dist
if [[ ! -f "$dist/index.html" ]]; then
    echo "Build the mobile UI first: (cd apps/mobile-ui && trunk build --locked)" >&2
    exit 1
fi
cargo build --locked --bins
bin_dir="${CARGO_TARGET_DIR:-target}/debug"
phone_bin="${MOBILE_GATEWAY_BIN:-$bin_dir/mobile-gateway}"
setup_logs
BENCH_LOGS=(gateway server1 server2 server3 agent1 agent2 phone1 phone2 phone3 ota-phone ota-fleet ota-agent upload deliver)
bench_exit_context="during the mobile OTA check"

fixtures=bench/fixtures/ota
trusted_keys="$fixtures/test-trusted-keys.json"
device_id=pi-gateway-01
target=pi-gateway
root="$logs/root"
state_db="$root/ota.db"
fleet_http=""
agent_http=""
phone_http=""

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

# Prints the HTTP address reported in a named mobile gateway log.
phone_addr() {
    sed -n 's/^Mobile gateway HTTP API listening on //p' "$logs/$1.log"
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
    "set": set,
    "sorted": sorted,
    "str": str,
    "tuple": tuple,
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

fetch_phone_ota() {
    request -o "$logs/ota-phone.log" "http://$1/api/ota"
}

phone_ota_is() {
    fetch_phone_ota "$1" && json_true "$logs/ota-phone.log" "$2"
}

fetch_fleet_status() {
    request -o "$logs/ota-fleet.log" "http://$fleet_http/ota/status"
}

fleet_status_is() {
    fetch_fleet_status && json_true "$logs/ota-fleet.log" "$1"
}

fetch_agent_status() {
    request -o "$logs/ota-agent.log" "http://$agent_http/api/status"
}

agent_status_is() {
    fetch_agent_status && json_true "$logs/ota-agent.log" "$1"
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

# Uploads one package fixture to the phone; sets upload_status, upload_body,
# upload_sha, and upload_size.
upload_phone_package() {
    local file="$1"
    upload_status="$(curl --noproxy '*' --silent --show-error --max-time 10 \
        -o "$logs/upload.log" -w '%{http_code}' \
        -H 'Content-Type: application/octet-stream' \
        --data-binary @"$file" "http://$phone_http/api/ota/packages")"
    upload_body="$(<"$logs/upload.log")"
    upload_sha="$(sed -nE 's/.*"sha256":"([0-9a-f]{64})".*/\1/p' <<<"$upload_body" | sed -n '1p')"
    upload_size="$(wc -c <"$file" | tr -d '[:space:]')"
}

# Uploads a fixture and requires HTTP 201 with the expected manifest fields.
upload_ok() {
    local fixture="$1" version="$2" expected_label="$3"
    upload_phone_package "$fixtures/$fixture"
    [[ "$upload_status" == 201 ]] ||
        fail "POST /api/ota/packages $fixture returned HTTP $upload_status: $upload_body"
    [[ -n "$upload_sha" ]] || fail "Upload response for $fixture has no sha256: $upload_body"
    json_expect "$logs/upload.log" "$fixture upload metadata" \
        "doc['schema'] == 1 and doc['sha256'] == '$upload_sha' and doc['kind'] == 'pi-os' and doc['target'] == '$target' and doc['version'] == $version and doc['label'] == '$expected_label' and doc['size'] == $upload_size"
}

# Posts a delivery request to the phone; sets deliver_status, deliver_body,
# and deliver_id (empty when the response has no row id).
deliver_phone() {
    local sha="$1"
    deliver_status="$(curl --noproxy '*' --silent --show-error --max-time 10 \
        -o "$logs/deliver.log" -w '%{http_code}' \
        -H 'Content-Type: application/json' \
        --data "{\"device_id\":\"$device_id\",\"sha256\":\"$sha\"}" \
        "http://$phone_http/api/ota/deliver")"
    deliver_body="$(<"$logs/deliver.log")"
    deliver_id="$(sed -nE 's/.*"id":([0-9]+).*/\1/p' <<<"$deliver_body" | sed -n '1p')"
}

# Waits until the phone logs a delivery outcome and fails unless the Pi's
# matching commit reply was logged first. The agent logs the commit line
# before sending its reply, so a phone that marks a delivery installed
# before the commit reply cannot satisfy this ordering check.
wait_phone_delivery_outcome() {
    local phone="$1" agent="$2" version="$3" outcome="$4" sha="$5" deadline
    local line="OTA delivery device=$device_id version=$version outcome=$outcome"
    local commit="OTA delivery commit device=$device_id version=$version sha256=$sha outcome=$outcome"
    deadline=$((SECONDS + 20))
    while ((SECONDS < deadline)); do
        if grep -Fq -- "$line" "$logs/$phone.log"; then
            if ! grep -Fq -- "$commit" "$logs/$agent.log"; then
                fail "Phone marked delivery version $version $outcome before the Pi commit reply (no '$commit' in $logs/$agent.log)"
            fi
            return 0
        fi
        sleep 0.05
    done
    fail "Timed out waiting for '$line' in $logs/$phone.log"
}

# ---- startup: bench router, fleet server, Pi agent, and phone ------------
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

start phone1 bench/client.json5 "$phone_bin" --store "$logs/phone.db" --ui-dir "$dist" \
    --ota-trusted-keys "$trusted_keys" 127.0.0.1:0
phone_pid=$!

deadline=$((SECONDS + 20))
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$server_pid" fleet-server
    require_alive "$agent_pid" ota-agent
    require_alive "$phone_pid" mobile-gateway
    phone_http="$(phone_addr phone1)"
    [[ -n "$phone_http" ]] && break
    sleep 0.05
done
[[ -n "$phone_http" ]] || fail "mobile-gateway did not report a listening address"
wait_until 10 "phone /api/ota enabled with empty state" phone_ota_is "$phone_http" \
    "doc['enabled'] is True and doc['packages'] == [] and doc['deliveries'] == []"

# ---- phase 1: cache v1, deliver while the fleet uplink is down -----------
upload_ok pi-os-v1.nixyota 1 0.1.0
sha1="$upload_sha"
size1="$upload_size"
wait_until 10 "phone cached v1" phone_ota_is "$phone_http" \
    "doc['enabled'] is True and len(doc['packages']) == 1 and doc['packages'][0]['sha256'] == '$sha1' and doc['packages'][0]['kind'] == 'pi-os' and doc['packages'][0]['target'] == '$target' and doc['packages'][0]['version'] == 1 and doc['packages'][0]['label'] == '0.1.0' and doc['packages'][0]['size'] == $size1 and doc['deliveries'] == []"

kill -9 "$server_pid" 2>/dev/null || true
wait "$server_pid" 2>/dev/null || true

deliver_phone "$sha1"
[[ "$deliver_status" == 202 ]] ||
    fail "POST /api/ota/deliver v1 returned HTTP $deliver_status: $deliver_body"
delivery1_id="$deliver_id"
[[ -n "$delivery1_id" ]] || fail "v1 deliver response has no id: $deliver_body"
json_expect "$logs/deliver.log" "v1 delivery starts pending" \
    "doc['schema'] == 1 and doc['id'] == $delivery1_id and doc['device_id'] == '$device_id' and doc['sha256'] == '$sha1' and doc['version'] == 1 and doc['state'] == 'pending' and doc['reported'] is False"

wait_log agent1 "OTA delivery begin device=$device_id version=1 sha256=$sha1 outcome=ready reason="
wait_log agent1 "OTA activating version=1 previous=none"
wait_log agent1 "OTA health check passed version=1"
wait_log agent1 "OTA activated version=1 previous=none"
wait_phone_delivery_outcome phone1 agent1 1 installed "$sha1"
wait_log phone1 "OTA report pending device=$device_id version=1"
require_current 1
wait_until 10 "agent active version 1" agent_status_is \
    "doc['state'] == 'active' and doc['active_version'] == 1 and doc['active_sha256'] == '$sha1' and doc['failed_version'] is None"
wait_until 10 "phone shows v1 installed and unreported" phone_ota_is "$phone_http" \
    "doc['enabled'] is True and len(doc['packages']) == 1 and len(doc['deliveries']) == 1 and doc['deliveries'][0]['id'] == $delivery1_id and doc['deliveries'][0]['device_id'] == '$device_id' and doc['deliveries'][0]['sha256'] == '$sha1' and doc['deliveries'][0]['version'] == 1 and doc['deliveries'][0]['state'] == 'installed' and doc['deliveries'][0]['active_version'] == 1 and doc['deliveries'][0]['reported'] is False"

# ---- phase 2: kill -9 the phone; delivery and cached package survive -----
kill -9 "$phone_pid" 2>/dev/null || true
wait "$phone_pid" 2>/dev/null || true
start phone2 bench/client.json5 "$phone_bin" --store "$logs/phone.db" --ui-dir "$dist" \
    --ota-trusted-keys "$trusted_keys" 127.0.0.1:0
phone_pid=$!

phone_http=""
deadline=$((SECONDS + 20))
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$agent_pid" ota-agent
    require_alive "$phone_pid" mobile-gateway
    phone_http="$(phone_addr phone2)"
    [[ -n "$phone_http" ]] && break
    sleep 0.05
done
[[ -n "$phone_http" ]] || fail "Restarted mobile-gateway did not report a listening address"
wait_until 10 "restarted phone kept the v1 delivery and cached package" phone_ota_is "$phone_http" \
    "doc['enabled'] is True and len(doc['packages']) == 1 and doc['packages'][0]['sha256'] == '$sha1' and len(doc['deliveries']) == 1 and doc['deliveries'][0]['id'] == $delivery1_id and doc['deliveries'][0]['state'] == 'installed' and doc['deliveries'][0]['active_version'] == 1 and doc['deliveries'][0]['reported'] is False"
wait_log phone2 "OTA report pending device=$device_id version=1"

# ---- phase 3: fleet returns; the phone reports delivery_ack --------------
start server2 bench/client.json5 "$bin_dir/fleet-server" --db "$logs/fleet.db" \
    --ota-trusted-keys "$trusted_keys" --heartbeat-timeout-ms 2000 --heartbeat-sweep-ms 200 \
    127.0.0.1:0
server_pid=$!

fleet_http=""
deadline=$((SECONDS + 20))
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$agent_pid" ota-agent
    require_alive "$phone_pid" mobile-gateway
    require_alive "$server_pid" fleet-server
    fleet_http="$(server_addr server2)"
    [[ -n "$fleet_http" ]] && break
    sleep 0.05
done
[[ -n "$fleet_http" ]] || fail "Restarted fleet server did not report a listening address"

wait_log server2 "OTA delivery ack device=$device_id version=1 outcome=installed" 20
wait_log phone2 "OTA report accepted device=$device_id version=1" 20
wait_until 10 "phone marks the v1 delivery reported" phone_ota_is "$phone_http" \
    "len(doc['deliveries']) == 1 and doc['deliveries'][0]['id'] == $delivery1_id and doc['deliveries'][0]['state'] == 'installed' and doc['deliveries'][0]['active_version'] == 1 and doc['deliveries'][0]['reported'] is True"
wait_until 15 "fleet shows device active version 1 after the phone report" fleet_status_is \
    "doc['enabled'] is True and len(doc['devices']) == 1 and doc['devices'][0]['device_id'] == '$device_id' and doc['devices'][0]['installed_version'] == 1 and doc['devices'][0]['installed_sha256'] == '$sha1' and doc['devices'][0]['state'] == 'active'"

# ---- phase 4: pending v4 survives a phone restart; bad health rolls back --
upload_ok pi-os-v4-bad-health.nixyota 4 0.4.0
sha4="$upload_sha"

kill -9 "$server_pid" 2>/dev/null || true
wait "$server_pid" 2>/dev/null || true
kill -9 "$agent_pid" 2>/dev/null || true
wait "$agent_pid" 2>/dev/null || true

deliver_phone "$sha4"
[[ "$deliver_status" == 202 ]] ||
    fail "POST /api/ota/deliver v4 returned HTTP $deliver_status: $deliver_body"
delivery4_id="$deliver_id"
[[ -n "$delivery4_id" ]] || fail "v4 deliver response has no id: $deliver_body"
json_expect "$logs/deliver.log" "v4 delivery starts pending" \
    "doc['id'] == $delivery4_id and doc['device_id'] == '$device_id' and doc['sha256'] == '$sha4' and doc['version'] == 4 and doc['state'] == 'pending' and doc['reported'] is False"
wait_log phone2 "OTA delivery pending device=$device_id version=4; retrying in "
if grep -Fq "OTA delivery device=$device_id version=4 outcome=" "$logs/phone2.log"; then
    fail "Phone recorded a v4 delivery outcome while the Pi was unreachable"
fi
wait_until 10 "phone keeps v4 pending while the Pi is down" phone_ota_is "$phone_http" \
    "doc['enabled'] is True and len(doc['packages']) == 2 and len(doc['deliveries']) == 2 and doc['deliveries'][0]['id'] == $delivery1_id and doc['deliveries'][0]['reported'] is True and doc['deliveries'][1]['id'] == $delivery4_id and doc['deliveries'][1]['device_id'] == '$device_id' and doc['deliveries'][1]['sha256'] == '$sha4' and doc['deliveries'][1]['version'] == 4 and doc['deliveries'][1]['state'] == 'pending' and doc['deliveries'][1]['reported'] is False"

kill -9 "$phone_pid" 2>/dev/null || true
wait "$phone_pid" 2>/dev/null || true
start phone3 bench/client.json5 "$phone_bin" --store "$logs/phone.db" --ui-dir "$dist" \
    --ota-trusted-keys "$trusted_keys" 127.0.0.1:0
phone_pid=$!

phone_http=""
deadline=$((SECONDS + 20))
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$phone_pid" mobile-gateway
    phone_http="$(phone_addr phone3)"
    [[ -n "$phone_http" ]] && break
    sleep 0.05
done
[[ -n "$phone_http" ]] || fail "Restarted mobile-gateway did not report a listening address"
wait_until 10 "pending v4 delivery survives the phone restart" phone_ota_is "$phone_http" \
    "len(doc['packages']) == 2 and len(doc['deliveries']) == 2 and doc['deliveries'][0]['id'] == $delivery1_id and doc['deliveries'][0]['state'] == 'installed' and doc['deliveries'][0]['reported'] is True and doc['deliveries'][1]['id'] == $delivery4_id and doc['deliveries'][1]['state'] == 'pending' and doc['deliveries'][1]['reported'] is False"
wait_log phone3 "OTA delivery pending device=$device_id version=4; retrying in "

start agent2 bench/client.json5 "$bin_dir/ota-agent" --root "$root" --state "$state_db" \
    --device-id "$device_id" --target "$target" --trusted-keys "$trusted_keys" \
    --heartbeat-interval-ms 100 127.0.0.1:0
agent_pid=$!

agent_http=""
deadline=$((SECONDS + 20))
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$phone_pid" mobile-gateway
    require_alive "$agent_pid" ota-agent
    agent_http="$(agent_addr agent2)"
    [[ -n "$agent_http" ]] && break
    sleep 0.05
done
[[ -n "$agent_http" ]] || fail "Restarted ota-agent did not report a listening address"
wait_log agent2 "OTA agent device=$device_id target=$target root=$root state=active active_version=1"
wait_log agent2 "OTA delivery begin device=$device_id version=4 sha256=$sha4 outcome=ready reason=" 20
wait_log agent2 "OTA activating version=4 previous=1"
wait_log agent2 "OTA health check failed version=4 exit=1"
wait_log agent2 "OTA rolled back version=4 previous=1 reason=health_check_failed"
wait_phone_delivery_outcome phone3 agent2 4 rolled_back "$sha4"
require_current 1
wait_until 10 "agent rolled back to v1" agent_status_is \
    "doc['state'] == 'rolled_back' and doc['active_version'] == 1 and doc['active_sha256'] == '$sha1' and doc['failed_version'] == 4 and doc['last_update']['version'] == 4 and doc['last_update']['outcome'] == 'rolled_back' and doc['last_update']['detail'] == 'health_check_failed'"
wait_log phone3 "OTA report pending device=$device_id version=4"
wait_until 10 "phone marks v4 rolled_back and unreported" phone_ota_is "$phone_http" \
    "doc['enabled'] is True and len(doc['deliveries']) == 2 and doc['deliveries'][0]['id'] == $delivery1_id and doc['deliveries'][0]['state'] == 'installed' and doc['deliveries'][0]['reported'] is True and doc['deliveries'][1]['id'] == $delivery4_id and doc['deliveries'][1]['state'] == 'rolled_back' and doc['deliveries'][1]['active_version'] == 1 and doc['deliveries'][1]['reported'] is False"

start server3 bench/client.json5 "$bin_dir/fleet-server" --db "$logs/fleet.db" \
    --ota-trusted-keys "$trusted_keys" --heartbeat-timeout-ms 2000 --heartbeat-sweep-ms 200 \
    127.0.0.1:0
server_pid=$!

fleet_http=""
deadline=$((SECONDS + 20))
while ((SECONDS < deadline)); do
    require_alive "$gateway_pid" edge-gateway
    require_alive "$agent_pid" ota-agent
    require_alive "$phone_pid" mobile-gateway
    require_alive "$server_pid" fleet-server
    fleet_http="$(server_addr server3)"
    [[ -n "$fleet_http" ]] && break
    sleep 0.05
done
[[ -n "$fleet_http" ]] || fail "Restarted fleet server did not report a listening address"

wait_log server3 "OTA delivery ack device=$device_id version=4 outcome=rolled_back" 20
wait_log phone3 "OTA report accepted device=$device_id version=4" 20
wait_until 10 "phone marks the v4 delivery reported" phone_ota_is "$phone_http" \
    "len(doc['deliveries']) == 2 and doc['deliveries'][1]['id'] == $delivery4_id and doc['deliveries'][1]['state'] == 'rolled_back' and doc['deliveries'][1]['active_version'] == 1 and doc['deliveries'][1]['reported'] is True"
wait_until 15 "fleet shows device rolled_back at installed version 1" fleet_status_is \
    "doc['enabled'] is True and len(doc['devices']) == 1 and doc['devices'][0]['device_id'] == '$device_id' and doc['devices'][0]['installed_version'] == 1 and doc['devices'][0]['installed_sha256'] == '$sha1' and doc['devices'][0]['state'] == 'rolled_back'"

# ---- phase 5: v5 installs from the phone; fleet reports active 5 ---------
upload_ok pi-os-v5.nixyota 5 0.5.0
sha5="$upload_sha"

deliver_phone "$sha5"
[[ "$deliver_status" == 202 ]] ||
    fail "POST /api/ota/deliver v5 returned HTTP $deliver_status: $deliver_body"
delivery5_id="$deliver_id"
[[ -n "$delivery5_id" ]] || fail "v5 deliver response has no id: $deliver_body"
json_expect "$logs/deliver.log" "v5 delivery starts pending" \
    "doc['id'] == $delivery5_id and doc['device_id'] == '$device_id' and doc['sha256'] == '$sha5' and doc['version'] == 5 and doc['state'] == 'pending' and doc['reported'] is False"

wait_log agent2 "OTA delivery begin device=$device_id version=5 sha256=$sha5 outcome=ready reason="
wait_log agent2 "OTA activating version=5 previous=1"
wait_log agent2 "OTA health check passed version=5"
wait_log agent2 "OTA activated version=5 previous=1"
wait_phone_delivery_outcome phone3 agent2 5 installed "$sha5"
require_current 5
require_previous 1
wait_log server3 "OTA delivery ack device=$device_id version=5 outcome=installed" 20
wait_log phone3 "OTA report accepted device=$device_id version=5" 20
wait_until 10 "agent active version 5" agent_status_is \
    "doc['state'] == 'active' and doc['active_version'] == 5 and doc['active_sha256'] == '$sha5' and doc['previous_version'] == 1 and doc['failed_version'] is None and doc['last_update']['version'] == 5 and doc['last_update']['outcome'] == 'active'"
wait_until 10 "phone shows the v5 delivery reported" phone_ota_is "$phone_http" \
    "doc['enabled'] is True and len(doc['deliveries']) == 3 and doc['deliveries'][2]['id'] == $delivery5_id and doc['deliveries'][2]['device_id'] == '$device_id' and doc['deliveries'][2]['sha256'] == '$sha5' and doc['deliveries'][2]['version'] == 5 and doc['deliveries'][2]['state'] == 'installed' and doc['deliveries'][2]['active_version'] == 5 and doc['deliveries'][2]['reported'] is True"
wait_until 15 "fleet shows device active version 5" fleet_status_is \
    "doc['enabled'] is True and len(doc['devices']) == 1 and doc['devices'][0]['device_id'] == '$device_id' and doc['devices'][0]['installed_version'] == 5 and doc['devices'][0]['installed_sha256'] == '$sha5' and doc['devices'][0]['state'] == 'active'"

# ---- phase 6: tampered upload, unknown sha, duplicate delivery ------------
tampered_sha="$(file_sha "$fixtures/pi-os-v2-tampered.nixyota")"
upload_phone_package "$fixtures/pi-os-v2-tampered.nixyota"
[[ "$upload_status" == 400 ]] ||
    fail "Tampered upload to the phone returned HTTP $upload_status, expected 400: $upload_body"
json_expect "$logs/upload.log" "tampered upload rejected" \
    "doc['schema'] == 1 and doc['error'] == 'invalid'"

unknown_sha=0000000000000000000000000000000000000000000000000000000000000000
deliver_phone "$unknown_sha"
[[ "$deliver_status" == 404 ]] ||
    fail "Unknown sha delivery returned HTTP $deliver_status, expected 404: $deliver_body"
json_expect "$logs/deliver.log" "unknown sha delivery rejected" \
    "doc['schema'] == 1 and doc['error'] == 'not_found'"

# Re-delivering a known package returns the existing row (200) and adds none.
deliver_phone "$sha5"
[[ "$deliver_status" == 200 ]] ||
    fail "Repeat v5 delivery returned HTTP $deliver_status, expected 200: $deliver_body"
json_expect "$logs/deliver.log" "repeat delivery reuses the existing row" \
    "doc['id'] == $delivery5_id and doc['state'] == 'installed' and doc['reported'] is True"

wait_until 10 "phone shows v1, v4, and v5 reported deliveries" phone_ota_is "$phone_http" \
    "doc['enabled'] is True and sorted(p['sha256'] for p in doc['packages']) == sorted(['$sha1', '$sha4', '$sha5']) and all(any(d['sha256'] == s and d['reported'] is True and d['state'] in ('installed', 'rolled_back') for d in doc['deliveries']) for s in ['$sha1', '$sha4', '$sha5'])"

fetch_phone_ota "$phone_http" || fail "Final GET /api/ota failed"
json_expect "$logs/ota-phone.log" "duplicate delivery rows" \
    "len(set((d['device_id'], d['sha256']) for d in doc['deliveries'])) == len(doc['deliveries']) and len(set(d['id'] for d in doc['deliveries'])) == len(doc['deliveries']) and len(set(p['sha256'] for p in doc['packages'])) == len(doc['packages'])"
json_expect "$logs/ota-phone.log" "final phone OTA state" \
    "len(doc['packages']) == 3 and len(doc['deliveries']) == 3 and sorted((p['version'], p['sha256'], p['kind'], p['target']) for p in doc['packages']) == sorted([(1, '$sha1', 'pi-os', '$target'), (4, '$sha4', 'pi-os', '$target'), (5, '$sha5', 'pi-os', '$target')]) and all(p['sha256'] != '$tampered_sha' for p in doc['packages']) and sorted((d['id'], d['device_id'], d['sha256'], d['version'], d['state'], d['active_version'], d['reported']) for d in doc['deliveries']) == sorted([($delivery1_id, '$device_id', '$sha1', 1, 'installed', 1, True), ($delivery4_id, '$device_id', '$sha4', 4, 'rolled_back', 1, True), ($delivery5_id, '$device_id', '$sha5', 5, 'installed', 5, True)])"

outcome_lines="$( { grep -hE '^OTA delivery device=' "$logs/phone1.log" "$logs/phone2.log" "$logs/phone3.log" || true; } | count_lines )"
((outcome_lines == 3)) ||
    fail "Expected 3 phone delivery outcome lines across restarts, got $outcome_lines"

echo "Mobile OTA bench passed: phone cached v1, delivered while uplink down, acked after Pi commit, report survived phone kill and fleet restart, bad-health v4 rolled back to v1, v5 installed, 0 duplicates"
