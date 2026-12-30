#!/usr/bin/env bash
# Verifies signed advisory inference end to end on the bench router: the
# verified model startup line, a silent normal prefix, medium/high/low advisory
# bands, GET /advisories matching the advisory logs and deterministic IDs,
# empty GET /faults with --device watched, the dashboard advisory panel, kill
# -9 restart durability with duplicate replay, canary scope gating and
# promotion, and rejected packages (tampered, bad-eval, wrong-target, missing
# trusted keys).
set -euo pipefail
export LC_ALL=C.UTF-8

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
source bench/lib.sh
fail() {
    printf '%s\n' "$*" >&2
    exit 1
}
find_chrome >/dev/null
[[ -f apps/dashboard/dist/index.html ]] ||
    fail "Build the dashboard first: (cd apps/dashboard && trunk build --locked)"
cargo build --locked --bins
bin_dir="${CARGO_TARGET_DIR:-target}/debug"
setup_logs
BENCH_LOGS=(gateway server1 server2 canary1 canary2 node-prefix node-full node-replay node-canary node-promoted)
bench_exit_context="during the advisory check"

analytics=bench/fixtures/analytics
replay_fixture="$analytics/advisory-replay-v1.jsonl"
model_json="$analytics/model-v1.json"
model_package="$analytics/model-v1.nixyota"
trusted_keys=bench/fixtures/ota/test-trusted-keys.json
device=devices/stm32-bme280/device.yaml

model_sha="$(sha256sum "$model_json" | cut -d' ' -f1)"
model_meta="$(python3 - "$model_json" <<'PY'
import json
import sys

model = json.load(open(sys.argv[1], encoding="utf-8"))
print(model["model_id"], model["model_version"], model["algorithm"])
PY
)" || fail "Failed to read model metadata from $model_json"
read -r model_id model_version model_algorithm <<<"$model_meta"
model_loaded="Advisory model loaded id=$model_id version=$model_version sha256=$model_sha algorithm=$model_algorithm target=fleet-server"

canary_node="$(device_node_id "$device")"
[[ -n "$canary_node" ]] || fail "No node_id in $device"

fixture_meta="$(python3 - "$replay_fixture" "$logs/normal-prefix.jsonl" "$canary_node" <<'PY'
import json
import sys

replay, prefix_path, canary = sys.argv[1:4]
lines = [line.rstrip("\n") for line in open(replay, encoding="utf-8") if line.strip()]
rows = [json.loads(line) for line in lines]
prefix = []
for line, row in zip(lines, rows):
    if row.get("label") != "normal":
        break
    prefix.append(line)
if not 0 < len(prefix) < len(rows):
    sys.exit("replay fixture needs a normal prefix followed by anomalies")
with open(prefix_path, "w", encoding="utf-8") as handle:
    handle.write("\n".join(prefix) + "\n")
nodes = sorted({row["node"] for row in rows})
if canary not in nodes or len(nodes) != 2:
    sys.exit(f"replay fixture nodes {nodes} do not include canary {canary} as one of two nodes")
other = next(node for node in nodes if node != canary)
other_rows = sum(row["node"] == other for row in rows)
print(len(rows), len(prefix), other_rows, other)
PY
)" || fail "Failed to inspect $replay_fixture"
read -r total_rows prefix_rows other_rows other_node <<<"$fixture_meta"
[[ -n "$other_node" && "$other_node" != "$canary_node" ]] ||
    fail "Replay fixture does not contain a second node besides $canary_node"

require_alive() {
    local pid="$1" name="$2"
    if ! kill -0 "$pid" 2>/dev/null; then
        fail "Bench process $name ($pid) exited $bench_exit_context"
    fi
}

# Removes a stopped pid from the cleanup list.
drop_pid() {
    local want="$1" pid kept=()
    for pid in "${pids[@]}"; do
        [[ "$pid" == "$want" ]] || kept+=("$pid")
    done
    pids=("${kept[@]}")
}

# Stops a background process with kill -9 and reaps it.
stop_pid() {
    local pid="$1"
    kill -9 "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
    drop_pid "$pid"
}

# Prints the HTTP address reported in a named server log, if any.
server_addr() {
    sed -n 's/^Fleet HTTP API listening on //p' "$logs/$1.log"
}

# Waits until a named server logs its listening address and sets addr.
wait_server() {
    local log_name="$1" pid="$2" deadline=$((SECONDS + 15))
    addr=""
    while ((SECONDS < deadline)); do
        require_alive "$pid" fleet-server
        addr="$(server_addr "$log_name")"
        [[ -n "$addr" ]] && return 0
        sleep 0.05
    done
    fail "Fleet server $log_name did not report a listening address"
}

# Counts gateway Acked lines across the whole run.
acked_count() {
    { grep -c '^Acked ' "$logs/gateway.log" || true; }
}

# Waits until the gateway has acknowledged at least want records.
wait_acks() {
    local want="$1" server_name="$2" server_pid="$3" deadline=$((SECONDS + 30))
    while ((SECONDS < deadline)); do
        require_alive "$gateway_pid" edge-gateway
        require_alive "$server_pid" fleet-server
        if (($(acked_count) >= want)); then
            return 0
        fi
        sleep 0.05
    done
    fail "Timed out waiting for $want acked records from $server_name (have $(acked_count))"
}

# Counts lines matching an extended regular expression in a named server log.
server_lines() {
    local log="$1" pattern="$2"
    { grep -cE -- "$pattern" "$logs/$log.log" || true; }
}

# Waits until a named server log has at least want lines matching pattern.
wait_server_lines() {
    local log="$1" pattern="$2" want="$3" description="$4" pid="$5"
    local deadline=$((SECONDS + 30))
    while ((SECONDS < deadline)); do
        require_alive "$gateway_pid" edge-gateway
        require_alive "$pid" fleet-server
        if (($(server_lines "$log" "$pattern") >= want)); then
            return 0
        fi
        sleep 0.05
    done
    fail "Timed out waiting for $want $description lines in $log.log (have $(server_lines "$log" "$pattern"))"
}

# Replays a dataset through node-sim at the bench cadence and checks its log.
run_replay() {
    local name="$1" dataset="$2" rows="$3"
    ZENOH_CONFIG=bench/client.json5 "$bin_dir/node-sim" --replay "$dataset" --interval-ms 20 \
        >"$logs/$name.log" 2>&1
    grep -Fxq "Replayed $rows readings" "$logs/$name.log" ||
        fail "node-sim $name did not report 'Replayed $rows readings': $(<"$logs/$name.log")"
}

require_model_loaded() {
    local log="$1"
    grep -Fxq "$model_loaded" "$logs/$log.log" ||
        fail "$log.log does not contain '$model_loaded'"
}

require_no_canary_scope() {
    local log="$1"
    if grep -Fq 'Advisory canary scope' "$logs/$log.log"; then
        fail "$log.log unexpectedly logged 'Advisory canary scope'"
    fi
}

# Fetches GET /advisories into a file and requires Cache-Control: no-store.
fetch_advisories() {
    local out="$1" address="$2"
    request -D "$out.headers" -o "$out" "http://$address/advisories"
    grep -qiE '^cache-control:[[:space:]]*no-store' "$out.headers" ||
        fail "GET /advisories did not send Cache-Control: no-store: $(<"$out.headers")"
}

# Validates GET /advisories schema, model, scope, entries, and deterministic
# advisory IDs against the advisory alert lines in a server log.
check_advisories() {
    local json="$1" log="$2" scope_kind="$3" scope_node="$4"
    python3 - "$json" "$logs/$log.log" "$model_id" "$model_version" "$model_sha" \
        "$model_algorithm" "$scope_kind" "$scope_node" <<'PY'
import json
import re
import sys

(json_path, log_path, model_id, model_version, model_sha, algorithm,
 scope_kind, scope_node) = sys.argv[1:9]
model_version = int(model_version)


def fail(message):
    print(f"Advisory check failed: {message}", file=sys.stderr)
    sys.exit(1)


doc = json.load(open(json_path, encoding="utf-8"))
if doc.get("schema") != 1:
    fail(f"{json_path}: schema is {doc.get('schema')!r}, expected 1")
if doc.get("enabled") is not True:
    fail(f"{json_path}: enabled is {doc.get('enabled')!r}, expected true")
expected_model = {
    "model_id": model_id,
    "model_version": model_version,
    "model_sha256": model_sha,
    "algorithm": algorithm,
}
if doc.get("model") != expected_model:
    fail(f"{json_path}: model is {doc.get('model')!r}, expected {expected_model!r}")
if scope_kind == "all":
    expected_scope = {"kind": "all", "node": None}
else:
    expected_scope = {
        "kind": "canary",
        "node": [int(scope_node[i:i + 2], 16) for i in range(0, len(scope_node), 2)],
    }
if doc.get("scope") != expected_scope:
    fail(f"{json_path}: scope is {doc.get('scope')!r}, expected {expected_scope!r}")

alert_pattern = re.compile(
    r"^Advisory alert advisory_id=(\S+) node=([0-9a-f]{32}) record=([0-9a-f]{32}) "
    r"confidence=(high|medium|low) routing=(advisory|needs_human_inspection) "
    r"score_milli_sigma=(\d+)$"
)
alerts = []
for line in open(log_path, encoding="utf-8"):
    line = line.rstrip("\n")
    if not line.startswith("Advisory alert "):
        continue
    match = alert_pattern.match(line)
    if match is None:
        fail(f"{log_path}: malformed advisory log line: {line!r}")
    alerts.append(match.groups())

entries = doc.get("advisories")
if not isinstance(entries, list):
    fail(f"{json_path}: advisories is not a list")
if len(entries) != len(alerts):
    fail(f"{json_path}: {len(entries)} advisories but {log_path} has {len(alerts)} Advisory alert lines")

seen = set()
for index, (entry, alert) in enumerate(zip(entries, alerts)):
    advisory_id, node_hex, record_hex, confidence, routing, score = alert
    expected_id = f"advisory-{model_id}-{model_version}-{node_hex}-{record_hex}"
    if advisory_id != expected_id:
        fail(f"log advisory id {advisory_id} is not the deterministic id {expected_id}")
    if advisory_id in seen:
        fail(f"duplicate advisory id {advisory_id}")
    seen.add(advisory_id)
    node = [int(node_hex[i:i + 2], 16) for i in range(0, 32, 2)]
    record = [int(record_hex[i:i + 2], 16) for i in range(0, 32, 2)]
    expected_fields = {
        "advisory_id": advisory_id,
        "model_id": model_id,
        "model_version": model_version,
        "model_sha256": model_sha,
        "node": node,
        "record": record,
        "score_milli_sigma": int(score),
        "confidence": confidence,
        "routing": routing,
    }
    for field, expected in expected_fields.items():
        if entry.get(field) != expected:
            fail(
                f"advisory {index} field {field} is {entry.get(field)!r}, "
                f"expected {expected!r} (log line {index})"
            )
    if confidence in ("medium", "high") and routing != "advisory":
        fail(f"advisory {index}: confidence {confidence} must route to advisory, got {routing}")
    if confidence == "low" and routing != "needs_human_inspection":
        fail(
            f"advisory {index}: confidence low must route to needs_human_inspection, "
            f"got {routing}"
        )
    detected = entry.get("detected_at_ms")
    if not isinstance(detected, int) or detected <= 0:
        fail(f"advisory {index}: invalid detected_at_ms {detected!r}")
    detail = entry.get("detail")
    if not isinstance(detail, str) or not detail:
        fail(f"advisory {index}: missing detail")
PY
}

# Fails unless the element with id "$1" is present and its body contains every
# string from "$3" on. "$2" is the element's closing tag.
require_element() {
    local id="$1" close="$2" body text
    shift 2
    if [[ "$page" != *"id=\"$id\""* ]]; then
        fail "The dashboard does not contain id=\"$id\": $page"
    fi
    body="$(sed -E "s/.*id=\"$id\"[^>]*>//; s/<\/$close>.*//" <<<"$page")"
    for text in "$@"; do
        if [[ "$body" != *"$text"* ]]; then
            fail "The dashboard element id=\"$id\" does not show '$text': $body"
        fi
    done
}

# Runs fleet-server with arguments that must be rejected at startup.
expect_rejected() {
    local name="$1" needle="$2"
    shift 2
    local output status
    set +e
    output="$(timeout 10 "$bin_dir/fleet-server" --db "$logs/rejected-$name.db" \
        --device "$device" "$@" 127.0.0.1:0 2>&1)"
    status=$?
    set -e
    ((status != 0)) || fail "$name model package was accepted (exit 0): $output"
    [[ "$output" == *"Advisory model rejected"* ]] ||
        fail "$name start did not log 'Advisory model rejected': $output"
    [[ "$output" == *"$needle"* ]] ||
        fail "$name rejection detail does not contain '$needle': $output"
    [[ "$output" != *"Advisory model loaded"* ]] ||
        fail "$name start logged 'Advisory model loaded': $output"
}

start gateway bench/gateway.json5 "$bin_dir/edge-gateway" --spool "$logs/spool.db"
gateway_pid=$!
start server1 bench/client.json5 "$bin_dir/fleet-server" --db "$logs/fleet.db" \
    --device "$device" --ota-trusted-keys "$trusted_keys" \
    --advisory-model-package "$model_package" 127.0.0.1:0
server1_pid=$!
wait_server server1 "$server1_pid"
addr1="$addr"
require_model_loaded server1
require_no_canary_scope server1

# Normal prefix: all readings commit, but no advisory is emitted or served.
run_replay node-prefix "$logs/normal-prefix.jsonl" "$prefix_rows"
acked_total=$prefix_rows
wait_acks "$acked_total" server1 "$server1_pid"
wait_server_lines server1 '^Committed .* outcome=new$' "$prefix_rows" "new commits" "$server1_pid"
prefix_dups="$(server_lines server1 '^Committed .* outcome=duplicate$')"
((prefix_dups == 0)) || fail "Normal prefix produced $prefix_dups duplicate commits"
prefix_alerts="$(server_lines server1 '^Advisory alert ')"
((prefix_alerts == 0)) || fail "Normal prefix produced $prefix_alerts advisory alerts"
fetch_advisories "$logs/prefix-advisories.json" "$addr1"
check_advisories "$logs/prefix-advisories.json" server1 all ""

# Full replay: the normal prefix is duplicate, the anomaly suffix emits all
# three confidence/routing bands.
run_replay node-full "$replay_fixture" "$total_rows"
acked_total=$((acked_total + total_rows))
wait_acks "$acked_total" server1 "$server1_pid"
wait_server_lines server1 '^Committed .* outcome=new$' "$total_rows" "new commits" "$server1_pid"
full_dups="$(server_lines server1 '^Committed .* outcome=duplicate$')"
((full_dups == prefix_rows)) ||
    fail "Expected $prefix_rows duplicate commits from the replayed normal prefix, got $full_dups"
grep -q '^Advisory alert .* confidence=medium routing=advisory ' "$logs/server1.log" ||
    fail "Replay emitted no confidence=medium routing=advisory advisory"
grep -q '^Advisory alert .* confidence=high routing=advisory ' "$logs/server1.log" ||
    fail "Replay emitted no confidence=high routing=advisory advisory"
grep -q '^Advisory alert .* confidence=low routing=needs_human_inspection ' "$logs/server1.log" ||
    fail "Replay emitted no confidence=low routing=needs_human_inspection advisory"

fetch_advisories "$logs/advisories.json" "$addr1"
check_advisories "$logs/advisories.json" server1 all ""
advisory_counts="$(python3 - "$logs/advisories.json" <<'PY'
import json
import sys
from collections import Counter

doc = json.load(open(sys.argv[1], encoding="utf-8"))
counts = Counter((a["confidence"], a["routing"]) for a in doc["advisories"])
print(
    len(doc["advisories"]),
    counts[("medium", "advisory")],
    counts[("high", "advisory")],
    counts[("low", "needs_human_inspection")],
)
PY
)" || fail "Failed to count advisories in $logs/advisories.json"
read -r advisory_total medium_count high_count low_count <<<"$advisory_counts"
((medium_count > 0 && high_count > 0 && low_count > 0)) ||
    fail "Expected medium/high advisory and low needs_human_inspection bands, got medium=$medium_count high=$high_count low=$low_count"

# Advisories must not leak into the deterministic fault surface.
request -o "$logs/faults.json" "http://$addr1/faults"
python3 - "$logs/faults.json" <<'PY' ||
import json
import sys

doc = json.load(open(sys.argv[1], encoding="utf-8"))
if doc != []:
    print(f"GET /faults returned {doc!r}", file=sys.stderr)
    sys.exit(1)
PY
    fail "GET /faults is not empty with --device watched (advisories leaked into faults)"

# Headless Chrome renders the advisory panel from the live server.
page="$(render "http://$addr1/")"
first_advisory_id="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1], encoding="utf-8"))["advisories"][0]["advisory_id"])' "$logs/advisories.json")"
require_element advisory-alerts div "$model_id" "version $model_version" 'all nodes' \
    medium high low Advisory 'Needs Human Inspection' "$first_advisory_id"

# kill -9 restart with the same --db keeps the advisories; replaying the same
# records yields duplicate commits and no duplicate advisories.
stop_pid "$server1_pid"
start server2 bench/client.json5 "$bin_dir/fleet-server" --db "$logs/fleet.db" \
    --device "$device" --ota-trusted-keys "$trusted_keys" \
    --advisory-model-package "$model_package" 127.0.0.1:0
server2_pid=$!
wait_server server2 "$server2_pid"
addr2="$addr"
require_model_loaded server2
require_no_canary_scope server2
fetch_advisories "$logs/advisories-after-restart.json" "$addr2"
python3 - "$logs/advisories.json" "$logs/advisories-after-restart.json" <<'PY' ||
import json
import sys

before = json.load(open(sys.argv[1], encoding="utf-8"))
after = json.load(open(sys.argv[2], encoding="utf-8"))
if before != after:
    print("Advisories changed across kill -9 restart with the same --db", file=sys.stderr)
    print(f"before: {before!r}", file=sys.stderr)
    print(f"after: {after!r}", file=sys.stderr)
    sys.exit(1)
PY
    fail "Advisories changed across kill -9 restart with the same --db"

run_replay node-replay "$replay_fixture" "$total_rows"
acked_total=$((acked_total + total_rows))
wait_acks "$acked_total" server2 "$server2_pid"
wait_server_lines server2 '^Committed .* outcome=duplicate$' "$total_rows" "duplicate commits" "$server2_pid"
new_after_restart="$(server_lines server2 '^Committed .* outcome=new$')"
((new_after_restart == 0)) ||
    fail "Replaying the same records after restart produced $new_after_restart new commits"
alerts_after_restart="$(server_lines server2 '^Advisory alert ')"
((alerts_after_restart == 0)) ||
    fail "Replaying duplicate records produced $alerts_after_restart advisory alerts"
fetch_advisories "$logs/advisories-after-replay.json" "$addr2"
python3 - "$logs/advisories.json" "$logs/advisories-after-replay.json" <<'PY' ||
import json
import sys

before = json.load(open(sys.argv[1], encoding="utf-8"))
after = json.load(open(sys.argv[2], encoding="utf-8"))
if before != after:
    print("Replaying duplicate records changed the advisory list", file=sys.stderr)
    sys.exit(1)
ids = [advisory["advisory_id"] for advisory in after["advisories"]]
if len(ids) != len(set(ids)):
    print(f"Duplicate advisory IDs after replay: {ids!r}", file=sys.stderr)
    sys.exit(1)
PY
    fail "Replaying the same records duplicated or changed advisories"

# Canary scope: a fresh server with --advisory-canary-node scores only the
# canary node, even though the other node's readings still commit.
stop_pid "$server2_pid"
start canary1 bench/client.json5 "$bin_dir/fleet-server" --db "$logs/canary.db" \
    --device "$device" --ota-trusted-keys "$trusted_keys" \
    --advisory-model-package "$model_package" \
    --advisory-canary-node "$canary_node" 127.0.0.1:0
canary1_pid=$!
wait_server canary1 "$canary1_pid"
addr_canary="$addr"
require_model_loaded canary1
grep -Fxq "Advisory canary scope node=$canary_node" "$logs/canary1.log" ||
    fail "Canary server did not log 'Advisory canary scope node=$canary_node'"
run_replay node-canary "$replay_fixture" "$total_rows"
acked_total=$((acked_total + total_rows))
wait_acks "$acked_total" canary1 "$canary1_pid"
wait_server_lines canary1 '^Committed .* outcome=new$' "$total_rows" "new commits" "$canary1_pid"
other_new="$( { grep -E "^Committed node=$other_node .* outcome=new$" "$logs/canary1.log" || true; } | count_lines)"
((other_new == other_rows)) ||
    fail "Canary run committed $other_new of $other_rows readings for non-canary node $other_node"
fetch_advisories "$logs/canary-advisories.json" "$addr_canary"
check_advisories "$logs/canary-advisories.json" canary1 canary "$canary_node"
canary_alert_count="$(server_lines canary1 '^Advisory alert ')"
((canary_alert_count > 0)) || fail "Canary run emitted no advisories"
leaked="$( { grep '^Advisory alert ' "$logs/canary1.log" | grep -v " node=$canary_node " || true; } )"
[[ -z "$leaked" ]] || fail "Canary scope leaked to another node: $leaked"
for band in 'confidence=medium routing=advisory' \
    'confidence=high routing=advisory' \
    'confidence=low routing=needs_human_inspection'; do
    grep -q "^Advisory alert .* $band " "$logs/canary1.log" ||
        fail "Canary run missing '$band'"
done

# Restart without the flag: scope becomes all, persisted advisories stay, and
# fresh readings for the second node are scored (the second node is promoted).
stop_pid "$canary1_pid"
start canary2 bench/client.json5 "$bin_dir/fleet-server" --db "$logs/canary.db" \
    --device "$device" --ota-trusted-keys "$trusted_keys" \
    --advisory-model-package "$model_package" 127.0.0.1:0
canary2_pid=$!
wait_server canary2 "$canary2_pid"
addr_promoted="$addr"
require_model_loaded canary2
require_no_canary_scope canary2
fetch_advisories "$logs/canary-restarted.json" "$addr_promoted"
python3 - "$logs/canary-advisories.json" "$logs/canary-restarted.json" <<'PY' ||
import json
import sys

before = json.load(open(sys.argv[1], encoding="utf-8"))
after = json.load(open(sys.argv[2], encoding="utf-8"))
if after.get("scope") != {"kind": "all", "node": None}:
    sys.exit(f"restart without the canary flag kept scope {after.get('scope')!r}")
if after.get("model") != before.get("model"):
    sys.exit("model changed across restart without the canary flag")
if after.get("advisories") != before.get("advisories"):
    sys.exit("advisories changed across restart without the canary flag")
PY
    fail "Canary restart without the flag did not keep scope all and the persisted advisories"

fresh_meta="$(python3 - "$replay_fixture" "$other_node" "$logs/second-node.jsonl" <<'PY'
import json
import sys

replay, other, out_path = sys.argv[1:4]
rows = []
for line in open(replay, encoding="utf-8"):
    if not line.strip():
        continue
    row = json.loads(line)
    if row["node"] != other or row.get("label") != "anomaly":
        continue
    row["record"] = "01" + row["record"][2:]
    rows.append(json.dumps(row, separators=(",", ":")))
if not rows:
    sys.exit(f"no anomaly rows for second node {other} in {replay}")
with open(out_path, "w", encoding="utf-8") as handle:
    handle.write("\n".join(rows) + "\n")
print(len(rows))
PY
)" || fail "Failed to derive fresh second-node readings from $replay_fixture"
fresh_rows="$fresh_meta"
run_replay node-promoted "$logs/second-node.jsonl" "$fresh_rows"
acked_total=$((acked_total + fresh_rows))
wait_acks "$acked_total" canary2 "$canary2_pid"
wait_server_lines canary2 '^Committed .* outcome=new$' "$fresh_rows" "new commits" "$canary2_pid"
fetch_advisories "$logs/promoted-advisories.json" "$addr_promoted"
python3 - "$logs/canary-restarted.json" "$logs/promoted-advisories.json" "$logs/canary2.log" \
    "$model_id" "$model_version" "$model_sha" "$model_algorithm" \
    "$canary_node" "$other_node" <<'PY' ||
import json
import re
import sys

(old_path, promoted_path, log_path, model_id, model_version, model_sha,
 algorithm, canary_node, other_node) = sys.argv[1:10]
model_version = int(model_version)


def fail(message):
    print(f"Advisory check failed: {message}", file=sys.stderr)
    sys.exit(1)


old_doc = json.load(open(old_path, encoding="utf-8"))
doc = json.load(open(promoted_path, encoding="utf-8"))
if doc.get("schema") != 1 or doc.get("enabled") is not True:
    fail(f"{promoted_path}: expected schema 1 and enabled true")
expected_model = {
    "model_id": model_id,
    "model_version": model_version,
    "model_sha256": model_sha,
    "algorithm": algorithm,
}
if doc.get("model") != expected_model:
    fail(f"{promoted_path}: model is {doc.get('model')!r}, expected {expected_model!r}")
if doc.get("scope") != {"kind": "all", "node": None}:
    fail(f"{promoted_path}: scope is {doc.get('scope')!r}, expected all nodes")
old_entries = old_doc["advisories"]
entries = doc["advisories"]
if len(entries) <= len(old_entries):
    fail(f"promotion produced no new advisories ({len(entries)} entries, {len(old_entries)} before)")
if entries[:len(old_entries)] != old_entries:
    fail("previously stored canary advisories changed after promotion")
canary_bytes = [int(canary_node[i:i + 2], 16) for i in range(0, 32, 2)]
other_bytes = [int(other_node[i:i + 2], 16) for i in range(0, 32, 2)]
if any(entry.get("node") != canary_bytes for entry in old_entries):
    fail("pre-promotion advisories were not all for the canary node")

alert_pattern = re.compile(
    r"^Advisory alert advisory_id=(\S+) node=([0-9a-f]{32}) record=([0-9a-f]{32}) "
    r"confidence=(high|medium|low) routing=(advisory|needs_human_inspection) "
    r"score_milli_sigma=(\d+)$"
)
alerts = []
for line in open(log_path, encoding="utf-8"):
    line = line.rstrip("\n")
    if not line.startswith("Advisory alert "):
        continue
    match = alert_pattern.match(line)
    if match is None:
        fail(f"{log_path}: malformed advisory log line: {line!r}")
    alerts.append(match.groups())
new_entries = entries[len(old_entries):]
if len(new_entries) != len(alerts):
    fail(f"{promoted_path}: {len(new_entries)} promoted advisories but {log_path} has {len(alerts)} alerts")
seen = {entry["advisory_id"] for entry in old_entries}
for index, (entry, alert) in enumerate(zip(new_entries, alerts)):
    advisory_id, node_hex, record_hex, confidence, routing, score = alert
    expected_id = f"advisory-{model_id}-{model_version}-{node_hex}-{record_hex}"
    if advisory_id != expected_id:
        fail(f"promoted advisory id {advisory_id} is not deterministic ({expected_id})")
    if advisory_id in seen:
        fail(f"duplicate advisory id {advisory_id}")
    seen.add(advisory_id)
    node = [int(node_hex[i:i + 2], 16) for i in range(0, 32, 2)]
    record = [int(record_hex[i:i + 2], 16) for i in range(0, 32, 2)]
    expected_fields = {
        "advisory_id": advisory_id,
        "model_id": model_id,
        "model_version": model_version,
        "model_sha256": model_sha,
        "node": node,
        "record": record,
        "score_milli_sigma": int(score),
        "confidence": confidence,
        "routing": routing,
    }
    for field, expected in expected_fields.items():
        if entry.get(field) != expected:
            fail(
                f"promoted advisory {index} field {field} is {entry.get(field)!r}, "
                f"expected {expected!r}"
            )
    if entry.get("node") != other_bytes:
        fail(f"promoted advisory {index} is for {entry.get('node')!r}, expected {other_node}")
bands = {(entry.get("confidence"), entry.get("routing")) for entry in new_entries}
if ("medium", "advisory") not in bands or ("high", "advisory") not in bands:
    fail(f"second node advisories missing medium/high advisory bands: {sorted(bands)}")
PY
    fail "Restarting without --advisory-canary-node did not promote the second node"

# Startup rejections: tampered, bad-eval, wrong-target, and missing keys.
expect_rejected tampered "payload SHA-256 mismatch" \
    --ota-trusted-keys "$trusted_keys" \
    --advisory-model-package "$analytics/model-v1-tampered.nixyota"
expect_rejected bad-eval "did not pass" \
    --ota-trusted-keys "$trusted_keys" \
    --advisory-model-package "$analytics/model-v1-bad-eval.nixyota"
expect_rejected wrong-target "wrong target" \
    --ota-trusted-keys "$trusted_keys" \
    --advisory-model-package "$analytics/model-v1-wrong-target.nixyota"
expect_rejected missing-trusted-keys "missing_trusted_keys" \
    --advisory-model-package "$model_package"

echo "Advisory bench passed: signed model verified, $advisory_total advisories ($((medium_count + high_count)) medium/high advisory, $low_count low needs_human_inspection), faults unchanged, dashboard rendered, restart durable, canary scope gated, tampered/bad-eval/wrong-target rejected"
