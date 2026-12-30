#!/usr/bin/env bash
# Renders the built dashboard in a headless browser from fixture API responses
# and checks that it shows the latest reading, every fault ID once, the OTA
# status panel, and the advisory alerts panel.
set -euo pipefail

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
source bench/lib.sh
fixtures=bench/fixtures/dashboard
dist=apps/dashboard/dist
if [[ ! -f "$dist/index.html" ]]; then
    echo "Build the dashboard first: (cd apps/dashboard && trunk build --locked)" >&2
    exit 1
fi
setup_logs
BENCH_LOGS=(fixture chrome)

python3 bench/serve-dashboard-fixture.py "$dist" "$fixtures" \
    >"$logs/address" 2>"$logs/fixture.log" &
pids+=("$!")
for _ in {1..50}; do
    [[ -s "$logs/address" ]] && break
    check_processes
    sleep 0.1
done

page="$(render "http://$(<"$logs/address")/")"
if [[ "$page" != *'id="latest-temperature">23.45 °C<'* ]]; then
    printf 'The dashboard does not show the latest reading:\n%s\n' "$page" >&2
    exit 1
fi
expected="$(fault_ids <"$fixtures/faults.json")"
shown="$(fault_ids <<<"$page")"
if [[ -z "$expected" || "$shown" != "$expected" ]]; then
    printf 'Fault IDs differ. Fixture:\n%s\nDashboard:\n%s\n' "$expected" "$shown" >&2
    exit 1
fi

# Fails unless the element with id "$1" is present and its body contains every
# string from "$3" on. "$2" is the element's closing tag.
require_element() {
    local id="$1" close="$2" body text
    shift 2
    if [[ "$page" != *"id=\"$id\""* ]]; then
        printf 'The dashboard does not contain id="%s":\n%s\n' "$id" "$page" >&2
        exit 1
    fi
    body="$(sed -E "s/.*id=\"$id\"[^>]*>//; s/<\/$close>.*//" <<<"$page")"
    for text in "$@"; do
        if [[ "$body" != *"$text"* ]]; then
            printf 'The dashboard element id="%s" does not show %s:\n%s\n' "$id" "$text" "$body" >&2
            exit 1
        fi
    done
}

require_element ota-status div pi-gateway-01 'version 2' online pi-gateway-02 stale paused completed
require_element advisory-alerts div temp-ewma-baseline 'version 1' 'all nodes' medium high low Advisory 'Needs Human Inspection'
echo "Dashboard check passed: latest reading, $(count_lines <<<"$expected") fault IDs, OTA status, and advisory alerts rendered"
