#!/usr/bin/env bash
# Renders the built dashboard in a headless browser from fixture API responses
# and checks that it shows the latest reading and every fault ID once.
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
echo "Dashboard check passed: latest reading and $(count_lines <<<"$expected") fault IDs rendered"
