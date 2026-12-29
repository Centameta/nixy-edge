#!/usr/bin/env bash
#
# bench/check-mobile-config.sh — end-to-end config request/apply conflict policy.
#
# Starts edge-gateway (Pi, bench/gateway.json5, hosts the bench router,
# --spool pi.db), fleet-server (bench/client.json5, --db fleet.db
# 127.0.0.1:0), mobile-gateway (phone, bench/client.json5, --store phone.db
# --ui-dir dist 127.0.0.1:0) and node-sim (NIXY_RECORD_PREFIX=0
# NIXY_INTERVAL_MS=1000).
#
# Asserts the §4.6 compare-and-swap conflict policy end to end:
#   * cloud POST /config revision 2 at 500 ms is applied by the node and
#     phone /api/config shows desired 2 / applied 2
#   * with the fleet server stopped, phone POST /api/config/request
#     {"node":...,"interval_ms":250} returns 202 pending with base_revision 2
#     and revision 3, and the phone log shows the pending request
#   * kill -9 the phone; restarting fleet-server with the same --db keeps
#     GET /config applied 2 and GET /config/desired revision 2
#   * cloud POST /config revision 4 at 200 ms is applied by the node
#   * restarting the phone with the same --store resumes the pending request,
#     gets conflict, marks it rejected_stale with the server detail, and
#     /api/config shows desired 4 / applied 4; the server never publishes
#     revision 3 and the node stays at 4
#   * re-request {"node":...,"interval_ms":250} derives base 4 / revision 5,
#     is accepted, is not shown applied until the node confirms it, and
#     /api/config shows accepted / desired 5 / applied 5
#   * stale cloud POST /config revision 3 at 999 ms returns 200, logs the
#     ignored stale post, publishes nothing, and leaves desired/applied 5
#   * a final fleet-server restart keeps applied 5 / desired 5
#
# Prints: Mobile config bench passed: cloud revision 2 applied, offline request
# base 2 rev 3 rejected at cloud revision 4, re-request rev 5 applied, stale
# cloud post ignored, 0 regressions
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

BENCH_LOGS=(gateway server1 server2 server3 phone1 phone2 node)
startup_deadline_s=15

fail() { printf 'check-mobile-config: %s\n' "$*" >&2; exit 1; }

# Exit if any of the named pids no longer refers to a live process.
require_alive() {
    local pid
    for pid in "$@"; do
        kill -0 "$pid" 2>/dev/null || fail "bench process pid $pid exited before the bench finished"
    done
}

server_addr() { sed -n 's/^Fleet HTTP API listening on //p' "$logs/$1.log"; }
phone_addr()  { sed -n 's/^Mobile gateway HTTP API listening on //p' "$logs/$1.log"; }

node='[1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1]'
node_hex='01010101010101010101010101010101'

# Waits until a command succeeds; returns 1 on timeout without exiting.
wait_ok() {
    local deadline=$((SECONDS + $1))
    shift
    while ((SECONDS < deadline)); do
        if "$@"; then
            return 0
        fi
        sleep 0.05
    done
    return 1
}

# Waits until a command succeeds; fails the check on timeout.
wait_until() {
    local seconds="$1" description="$2"
    shift 2
    wait_ok "$seconds" "$@" || fail "timed out waiting for $description"
}

# True when a named process log has a line matching an extended regex.
log_matches() {
    grep -qE "$2" "$logs/$1.log" 2>/dev/null
}

# True when the fleet server's /config or /config/desired body contains the
# node at the given revision and interval.
server_config_contains() {
    local addr="$1" path="$2" rev="$3" ms="$4" body
    body="$(request "http://$addr/$path" 2>/dev/null)" || return 1
    [[ "$body" == *"\"node\":$node,\"revision\":$rev,\"interval_ms\":$ms"* ]]
}

# True when phone /api/config shows the given desired and applied snapshots.
phone_config_matches() {
    local addr="$1" drev="$2" dms="$3" arev="$4" ams="$5" body
    body="$(request "http://$addr/api/config" 2>/dev/null)" || return 1
    [[ "$body" == *"\"desired\":{\"revision\":$drev,\"interval_ms\":$dms}"* ]] || return 1
    [[ "$body" == *"\"applied\":{\"revision\":$arev,\"interval_ms\":$ams}"* ]]
}

# True when phone /api/config has a request row with the given fields. The
# detail argument is an extended regex matched inside the JSON string.
phone_config_has_request() {
    local addr="$1" rev="$2" base="$3" ms="$4" state="$5" detail="$6" body pattern
    body="$(request "http://$addr/api/config" 2>/dev/null)" || return 1
    pattern="\"revision\":$rev,\"base_revision\":$base,\"interval_ms\":$ms,\"state\":\"$state\",\"detail\":\"$detail\""
    [[ "$body" =~ $pattern ]]
}

# Prints the number of config request rows in phone /api/config.
phone_request_count() {
    local addr="$1" body
    body="$(request "http://$addr/api/config" 2>/dev/null)" || return 1
    printf '%s' "$body" | { grep -o '"base_revision":' || true; } | count_lines
}

# True when node-sim logged that it applied the given revision and interval.
node_applied() {
    require_alive "$node_pid"
    grep -Fq "Applied reporting config revision $1 with interval $2 ms" "$logs/node.log"
}

# POSTs a JSON body and prints the HTTP status code.
post_json() {
    local url="$1" payload="$2" out="$3"
    curl --noproxy '*' --silent --show-error --max-time 5 \
        -H 'Content-Type: application/json' --data "$payload" \
        -o "$out" -w '%{http_code}' "$url"
}

# Cloud POST /config; fails unless the server returns 200.
post_cloud() {
    local addr="$1" revision="$2" interval="$3" out="$4" status payload
    payload="{\"node\":$node,\"revision\":$revision,\"interval_ms\":$interval}"
    status="$(post_json "http://$addr/config" "$payload" "$out")" ||
        fail "POST /config revision $revision failed"
    [[ "$status" == 200 ]] ||
        fail "POST /config revision $revision returned HTTP $status: $(cat "$out" 2>/dev/null || true)"
}

# Phone POST /api/config/request for 250 ms; fails unless it returns 202.
post_phone_request() {
    local addr="$1" out="$2" status
    status="$(post_json "http://$addr/api/config/request" \
        "{\"node\":$node,\"interval_ms\":250}" "$out")" ||
        fail "POST /api/config/request failed"
    [[ "$status" == 202 ]] ||
        fail "POST /api/config/request returned HTTP $status: $(cat "$out" 2>/dev/null || true)"
}

# True when the phone has live readings and reports its uplink online.
phone_ready() {
    require_alive "$gateway_pid" "$server1_pid" "$phone1_pid" "$node_pid"
    grep -Fq 'Publishing simulated STM32 readings' "$logs/node.log" || return 1
    local body count
    body="$(request "http://$phone1_addr/api/readings" 2>/dev/null)" || return 1
    count="$(printf '%s' "$body" | { grep -o '"temperature_centi_c"' || true; } | count_lines)"
    ((count >= 2)) || return 1
    body="$(request "http://$phone1_addr/api/status" 2>/dev/null)" || return 1
    [[ "$body" == *'"uplink":"online"'* ]]
}

# ---- topology ------------------------------------------------------------

echo "check-mobile-config: starting topology" >&2

setup_logs
bench_exit_context="during the mobile config check"

start gateway bench/gateway.json5 "$bin_dir/edge-gateway" --spool "$logs/pi.db"
gateway_pid=$!
deadline=$((SECONDS + startup_deadline_s))
while ! grep -qm1 'Relaying node telemetry through durable spool' "$logs/gateway.log"; do
    require_alive "$gateway_pid"
    ((SECONDS >= deadline)) && fail "edge-gateway did not start"
    sleep 0.05
done

start server1 bench/client.json5 "$bin_dir/fleet-server" --db "$logs/fleet.db" 127.0.0.1:0
server1_pid=$!
server1_addr=""
deadline=$((SECONDS + startup_deadline_s))
while [[ -z "$server1_addr" ]]; do
    require_alive "$gateway_pid" "$server1_pid"
    ((SECONDS >= deadline)) && fail "fleet server did not report a listening address"
    sleep 0.05
    server1_addr="$(server_addr server1)"
done

start phone1 bench/client.json5 "$phone_bin" --store "$logs/phone.db" --ui-dir "$dist" 127.0.0.1:0
phone1_pid=$!
phone1_addr=""
deadline=$((SECONDS + startup_deadline_s))
while [[ -z "$phone1_addr" ]]; do
    require_alive "$gateway_pid" "$server1_pid" "$phone1_pid"
    ((SECONDS >= deadline)) && fail "mobile gateway did not report a listening address"
    sleep 0.05
    phone1_addr="$(phone_addr phone1)"
done

start node bench/client.json5 env NIXY_RECORD_PREFIX=0 NIXY_INTERVAL_MS=1000 "$bin_dir/node-sim"
node_pid=$!

wait_until 30 "phone readings and uplink online" phone_ready

# ---- phase A: cloud revision 2 ------------------------------------------

echo "check-mobile-config: cloud revision 2 at 500 ms" >&2
post_cloud "$server1_addr" 2 500 "$logs/post2.body"
wait_until 20 "node-sim to apply revision 2 at 500 ms" node_applied 2 500
wait_until 20 "phone /api/config to show desired 2 / applied 2" \
    phone_config_matches "$phone1_addr" 2 500 2 500
wait_until 10 "fleet GET /config applied revision 2" \
    server_config_contains "$server1_addr" config 2 500
wait_until 10 "fleet GET /config/desired revision 2" \
    server_config_contains "$server1_addr" config/desired 2 500
wait_until 10 "server applied config log for revision 2" \
    log_matches server1 "^Applied config node=$node_hex revision=2 interval_ms=500 outcome=new$"

# ---- phase B: offline phone request base 2 / revision 3 -----------------

echo "check-mobile-config: fleet server down, phone request base 2 revision 3" >&2
kill -9 "$server1_pid" 2>/dev/null || true
wait "$server1_pid" 2>/dev/null || true

post_phone_request "$phone1_addr" "$logs/request1.body"
body="$(<"$logs/request1.body")"
[[ "$body" == *'"state":"pending"'* ]] ||
    fail "first phone config request is not pending: $body"
[[ "$body" == *'"base_revision":2,"revision":3,"interval_ms":250'* ]] ||
    fail "first phone config request expected base 2 / revision 3 / interval 250: $body"
wait_until 10 "phone log pending request line" \
    log_matches phone1 "^Config request pending node=$node_hex base=2 revision=3; retrying in [0-9]+ ms$"
wait_until 10 "phone /api/config pending request" \
    phone_config_has_request "$phone1_addr" 3 2 250 pending ""
wait_until 10 "phone /api/config still shows desired 2 / applied 2" \
    phone_config_matches "$phone1_addr" 2 500 2 500

# ---- phase C: phone kill -9, server restart durability ------------------

echo "check-mobile-config: kill -9 phone, restart fleet server" >&2
kill -9 "$phone1_pid" 2>/dev/null || true
wait "$phone1_pid" 2>/dev/null || true

start server2 bench/client.json5 "$bin_dir/fleet-server" --db "$logs/fleet.db" 127.0.0.1:0
server2_pid=$!
server2_addr=""
deadline=$((SECONDS + startup_deadline_s))
while [[ -z "$server2_addr" ]]; do
    require_alive "$gateway_pid" "$server2_pid" "$node_pid"
    ((SECONDS >= deadline)) && fail "restarted fleet server did not report a listening address"
    sleep 0.05
    server2_addr="$(server_addr server2)"
done

server_config_contains "$server2_addr" config 2 500 ||
    fail "fleet-server restart lost applied revision 2: $(request "http://$server2_addr/config" 2>/dev/null || true)"
server_config_contains "$server2_addr" config/desired 2 500 ||
    fail "fleet-server restart lost desired revision 2: $(request "http://$server2_addr/config/desired" 2>/dev/null || true)"

# ---- phase D: cloud revision 4 while the phone is down ------------------

echo "check-mobile-config: cloud revision 4 at 200 ms" >&2
post_cloud "$server2_addr" 4 200 "$logs/post4.body"
wait_until 20 "node-sim to apply revision 4 at 200 ms" node_applied 4 200
wait_until 10 "server applied config log for revision 4" \
    log_matches server2 "^Applied config node=$node_hex revision=4 interval_ms=200 outcome=new$"
wait_until 10 "fleet GET /config applied revision 4" \
    server_config_contains "$server2_addr" config 4 200
wait_until 10 "fleet GET /config/desired revision 4" \
    server_config_contains "$server2_addr" config/desired 4 200

# ---- phase E: phone restart resumes the pending request -----------------

echo "check-mobile-config: restart phone, pending request conflicts" >&2
start phone2 bench/client.json5 "$phone_bin" --store "$logs/phone.db" --ui-dir "$dist" 127.0.0.1:0
phone2_pid=$!
phone2_addr=""
deadline=$((SECONDS + startup_deadline_s))
while [[ -z "$phone2_addr" ]]; do
    require_alive "$gateway_pid" "$server2_pid" "$phone2_pid" "$node_pid"
    ((SECONDS >= deadline)) && fail "restarted mobile gateway did not report a listening address"
    sleep 0.05
    phone2_addr="$(phone_addr phone2)"
done

wait_until 20 "phone log conflict for the resumed pending request" \
    log_matches phone2 "^Config request node=$node_hex base=2 revision=3 outcome=conflict$"
wait_until 10 "server log base_mismatch conflict" \
    log_matches server2 "^Config request conflict node=$node_hex base=2 revision=3 reason=base_mismatch current_desired=4 current_applied=4$"
wait_until 10 "phone /api/config desired 4 / applied 4" \
    phone_config_matches "$phone2_addr" 4 200 4 200
wait_until 10 "phone /api/config rejected_stale request" \
    phone_config_has_request "$phone2_addr" 3 2 250 rejected_stale \
    "base revision 2 does not match current desired revision 4"
[[ "$(phone_request_count "$phone2_addr")" == 1 ]] ||
    fail "expected one config request row after the conflict, got $(phone_request_count "$phone2_addr" 2>/dev/null || true)"

if log_matches server2 "^Config request accepted node=$node_hex base=2 revision=3"; then
    fail "fleet server accepted the stale phone request revision 3"
fi
if log_matches server2 "^Applied config node=$node_hex revision=3 "; then
    fail "fleet server recorded applied revision 3 from a stale phone request"
fi
if grep -qE 'reporting config revision 3( |\()' "$logs/node.log"; then
    fail "node-sim received stale revision 3 after the phone conflict: $(grep -E 'reporting config revision 3( |\()' "$logs/node.log")"
fi
server_config_contains "$server2_addr" config/desired 4 200 ||
    fail "stale phone request changed desired config: $(request "http://$server2_addr/config/desired" 2>/dev/null || true)"
server_config_contains "$server2_addr" config 4 200 ||
    fail "stale phone request changed applied config: $(request "http://$server2_addr/config" 2>/dev/null || true)"

# ---- phase F: re-request derives base 4 / revision 5 --------------------

echo "check-mobile-config: re-request base 4 revision 5" >&2
post_phone_request "$phone2_addr" "$logs/request2.body"
body="$(<"$logs/request2.body")"
[[ "$body" == *'"state":"pending"'* ]] ||
    fail "second phone config request is not pending: $body"
[[ "$body" == *'"base_revision":4,"revision":5,"interval_ms":250'* ]] ||
    fail "second phone config request expected base 4 / revision 5 / interval 250: $body"

# Pause node-sim so the accepted revision 5 cannot be confirmed applied
# before we inspect the server and phone: desired must advance to 5 while
# applied stays at the node-confirmed 4.
kill -STOP "$node_pid"
unconfirmed=0
if wait_ok 20 log_matches phone2 "^Config request node=$node_hex base=4 revision=5 outcome=accepted$" &&
    phone_config_matches "$phone2_addr" 5 250 4 200 &&
    server_config_contains "$server2_addr" config/desired 5 250 &&
    server_config_contains "$server2_addr" config 4 200 &&
    ! log_matches node "^Applied reporting config revision 5 "; then
    unconfirmed=1
fi
kill -CONT "$node_pid" 2>/dev/null || true
((unconfirmed)) ||
    fail "revision 5 was shown applied before node-sim confirmed it (or the accepted request did not derive base 4 / revision 5)"

wait_until 20 "node-sim to apply revision 5 at 250 ms" node_applied 5 250
wait_until 10 "server accepted request log for revision 5" \
    log_matches server2 "^Config request accepted node=$node_hex base=4 revision=5 interval_ms=250$"
wait_until 10 "server applied config log for revision 5" \
    log_matches server2 "^Applied config node=$node_hex revision=5 interval_ms=250 outcome=new$"
wait_until 10 "fleet GET /config applied revision 5" \
    server_config_contains "$server2_addr" config 5 250
wait_until 10 "fleet GET /config/desired revision 5" \
    server_config_contains "$server2_addr" config/desired 5 250
wait_until 10 "phone /api/config desired 5 / applied 5" \
    phone_config_matches "$phone2_addr" 5 250 5 250
wait_until 10 "phone cached applied config revision 5 from the node" \
    log_matches phone2 "^Cached applied config node=$node_hex revision=5 interval_ms=250$"
wait_until 10 "phone /api/config accepted request" \
    phone_config_has_request "$phone2_addr" 5 4 250 accepted "desired config accepted"
phone_config_has_request "$phone2_addr" 3 2 250 rejected_stale \
    "base revision 2 does not match current desired revision 4" ||
    fail "phone /api/config lost the rejected_stale request after the re-request"
[[ "$(phone_request_count "$phone2_addr")" == 2 ]] ||
    fail "expected two config request rows after the re-request, got $(phone_request_count "$phone2_addr" 2>/dev/null || true)"

# ---- phase G: stale cloud post revision 3 at 999 ms ---------------------

echo "check-mobile-config: stale cloud POST revision 3 at 999 ms" >&2
post_cloud "$server2_addr" 3 999 "$logs/post-stale.body"
body="$(<"$logs/post-stale.body")"
[[ "$body" == *"\"node\":$node,\"revision\":5,\"interval_ms\":250"* ]] ||
    fail "stale cloud POST /config did not return the current desired revision 5: $body"
log_matches server2 "^Ignored stale desired config node=$node_hex revision=3 current=5$" ||
    fail "fleet server did not log the ignored stale desired config"
sleep 0.5
if log_matches server2 "^Config request accepted node=$node_hex base=2 revision=3"; then
    fail "fleet server accepted the stale phone request revision 3"
fi
if grep -qE 'reporting config revision 3( |\()' "$logs/node.log"; then
    fail "node-sim received stale revision 3 from the cloud post: $(grep -E 'reporting config revision 3( |\()' "$logs/node.log")"
fi
server_config_contains "$server2_addr" config/desired 5 250 ||
    fail "stale cloud POST changed desired config: $(request "http://$server2_addr/config/desired" 2>/dev/null || true)"
server_config_contains "$server2_addr" config 5 250 ||
    fail "stale cloud POST changed applied config: $(request "http://$server2_addr/config" 2>/dev/null || true)"
phone_config_matches "$phone2_addr" 5 250 5 250 ||
    fail "stale cloud POST changed phone /api/config: $(request "http://$phone2_addr/api/config" 2>/dev/null || true)"

# ---- phase H: final fleet-server restart durability ---------------------

echo "check-mobile-config: restart fleet server, desired/applied stay 5" >&2
kill -9 "$server2_pid" 2>/dev/null || true
wait "$server2_pid" 2>/dev/null || true

start server3 bench/client.json5 "$bin_dir/fleet-server" --db "$logs/fleet.db" 127.0.0.1:0
server3_pid=$!
server3_addr=""
deadline=$((SECONDS + startup_deadline_s))
while [[ -z "$server3_addr" ]]; do
    require_alive "$gateway_pid" "$server3_pid" "$phone2_pid" "$node_pid"
    ((SECONDS >= deadline)) && fail "second restarted fleet server did not report a listening address"
    sleep 0.05
    server3_addr="$(server_addr server3)"
done

server_config_contains "$server3_addr" config 5 250 ||
    fail "fleet-server restart lost applied revision 5: $(request "http://$server3_addr/config" 2>/dev/null || true)"
server_config_contains "$server3_addr" config/desired 5 250 ||
    fail "fleet-server restart lost desired revision 5: $(request "http://$server3_addr/config/desired" 2>/dev/null || true)"

printf 'Mobile config bench passed: cloud revision 2 applied, offline request base 2 rev 3 rejected at cloud revision 4, re-request rev 5 applied, stale cloud post ignored, 0 regressions\n'
