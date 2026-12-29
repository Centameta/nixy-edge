#!/usr/bin/env bash
# Renders the built mobile PWA in a headless browser from fixture API responses
# and checks the local plot, queue counts, config view, OTA updates view,
# manifest, and service worker marker.
set -euo pipefail

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
source bench/lib.sh
fixtures=bench/fixtures/mobile
dist=apps/mobile-ui/dist
if [[ ! -f "$dist/index.html" ]]; then
    echo "Build the mobile UI first: (cd apps/mobile-ui && trunk build --locked)" >&2
    exit 1
fi
setup_logs
BENCH_LOGS=(fixture chrome)

python3 bench/serve-mobile-fixture.py "$dist" "$fixtures" \
    >"$logs/address" 2>"$logs/fixture.log" &
pids+=("$!")
for _ in {1..50}; do
    [[ -s "$logs/address" ]] && break
    check_processes
    sleep 0.1
done

page="$(render "http://$(<"$logs/address")/")"

# Fails unless the element with id "$1" is present and its body contains every
# string from "$3" on. "$2" is the element's closing tag.
require_element() {
    local id="$1" close="$2" body text
    shift 2
    if [[ "$page" != *"id=\"$id\""* ]]; then
        printf 'The mobile UI does not contain id="%s":\n%s\n' "$id" "$page" >&2
        exit 1
    fi
    body="$(sed -E "s/.*id=\"$id\"[^>]*>//; s/<\/$close>.*//" <<<"$page")"
    for text in "$@"; do
        if [[ "$body" != *"$text"* ]]; then
            printf 'The mobile UI element id="%s" does not show %s:\n%s\n' "$id" "$text" "$body" >&2
            exit 1
        fi
    done
}

require_element latest-temperature p '24.15 °C'

if [[ "$page" != *'id="local-chart"'* ]]; then
    printf 'The mobile UI does not contain id="local-chart":\n%s\n' "$page" >&2
    exit 1
fi
chart="$(sed -E 's/.*id="local-chart"[^>]*>//; s/<\/div>.*//' <<<"$page")"
points_re='points="([^"]*)"'
if [[ "$chart" != *'<polyline'* ]] || [[ ! "$chart" =~ $points_re ]]; then
    printf 'The mobile UI local chart has no polyline:\n%s\n' "$chart" >&2
    exit 1
fi
points="${BASH_REMATCH[1]}"
if [[ -z "${points//[[:space:]]/}" ]]; then
    printf 'The mobile UI local chart polyline is empty:\n%s\n' "$chart" >&2
    exit 1
fi

pending_re='Pending: 3([^0-9]|$)'
if [[ ! "$page" =~ $pending_re ]]; then
    printf 'The mobile UI does not show Pending: 3:\n%s\n' "$page" >&2
    exit 1
fi

require_element config-requested div 'revision 2 ·' rejected_stale
require_element config-desired div 'revision 3 ·'
require_element config-applied div 'revision 1 ·'

require_element ota-packages div '4f6b3095f5f3' pi-os pi-gateway 'version 2' 'version 3'
require_element ota-deliveries div pi-gateway-01 'version 2' installed reported 'version 3' rolled_back unreported

manifest_re='<link[^>]*rel="manifest"[^>]*href="/manifest.webmanifest"|<link[^>]*href="/manifest.webmanifest"[^>]*rel="manifest"'
if [[ ! "$page" =~ $manifest_re ]]; then
    printf 'The mobile UI does not link /manifest.webmanifest:\n%s\n' "$page" >&2
    exit 1
fi

if [[ "$page" != *'data-sw="registered"'* ]]; then
    printf 'The mobile UI does not set data-sw="registered":\n%s\n' "$page" >&2
    exit 1
fi

echo "Mobile UI check passed: latest reading 24.15 °C, chart, pending count, config revisions, OTA packages and deliveries, manifest, and service worker rendered"
