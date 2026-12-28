#!/usr/bin/env bash
# Shared helpers for the bench harness scripts (bench/check*.sh).
# Source from the repository root after cd'ing there:
#   source bench/lib.sh

# Log files dumped on failure, in display order.
BENCH_LOGS=(gateway server node)
# Suffix used by check_processes when a tracked process has exited.
bench_exit_context="before the bench finished"

# Temp log directory and tracked background pids, set by setup_logs.
logs=""
pids=()

# Create the temp log directory, reset the pid list, and trap cleanup on EXIT.
setup_logs() {
    logs="$(mktemp -d)"
    pids=()
    trap cleanup EXIT
}

# Stop tracked processes, dump their logs on failure, and remove the log dir.
cleanup() {
    local status=$?
    if ((${#pids[@]})); then
        kill "${pids[@]}" 2>/dev/null || true
        wait "${pids[@]}" 2>/dev/null || true
    fi
    if ((status != 0)); then
        local name log
        for name in "${BENCH_LOGS[@]}"; do
            log="$logs/$name.log"
            if [[ -f "$log" ]]; then
                printf '\n--- %s ---\n' "$log" >&2
                cat "$log" >&2
            fi
        done
    fi
    rm -rf -- "$logs"
}

# Start a process with ZENOH_CONFIG set, logging to $logs/<name>.log.
start() {
    local name="$1" config="$2"
    shift 2
    # Callers may read the log before the background shell has opened it.
    : >"$logs/$name.log"
    ZENOH_CONFIG="$config" "$@" >"$logs/$name.log" 2>&1 &
    pids+=("$!")
}

# Exit with an error if any tracked process has died.
check_processes() {
    local pid
    for pid in "${pids[@]}"; do
        if ! kill -0 "$pid" 2>/dev/null; then
            echo "Bench process $pid exited $bench_exit_context" >&2
            exit 1
        fi
    done
}

# Print the fleet HTTP API address reported in the server log, if any.
fleet_addr() {
    sed -n 's/^Fleet HTTP API listening on //p' "$logs/server.log"
}

# curl wrapper for bench HTTP checks.
request() {
    curl --noproxy '*' --fail --silent --show-error --max-time 2 "$@"
}

# Wait until a gateway log has had no new Spooled or Evicted line for at least
# one second, giving up after 20 seconds. SECONDS counts whole seconds, so a
# difference of 2 guarantees at least one.
# Use this before crashing a gateway whose log must match its spool: a frame is
# committed before it is logged, so a fixed sleep can end between the two on a
# slow machine. Only call it once no process is publishing to the gateway.
wait_log_quiet() {
    local log="$logs/$1.log" lines last="" quiet_since=$SECONDS
    local deadline=$((SECONDS + 20))
    while ((SECONDS < deadline)); do
        lines="$({ grep -cE '^(Spooled|Evicted) ' "$log" || true; })"
        if [[ "$lines" != "$last" ]]; then
            last="$lines"
            quiet_since=$SECONDS
        elif ((SECONDS - quiet_since >= 2)); then
            return 0
        fi
        sleep 0.1
    done
    echo "Log $1 was still growing after 20 seconds" >&2
    return 1
}

# Counts stdin lines with bash so checks need no wc/awk/python.
count_lines() {
    local n=0 _
    while IFS= read -r _; do
        n=$((n + 1))
    done
    printf '%d\n' "$n"
}

# Converts a 32-hex ID to the decimal JSON array the fleet API returns.
hex_id_json() {
    local hex="$1" out="" i
    for ((i = 0; i < 32; i += 2)); do
        out+="${out:+,}$((16#${hex:i:2}))"
    done
    printf '[%s]' "$out"
}

# Prints the node ID in a device description.
device_node_id() {
    sed -nE "s/^node_id: *[\"']([0-9a-fA-F]{32})[\"'].*/\1/p" "$1"
}

# Builds a device and starts the simulated chain: gateway, fleet server, and
# the device's firmware in LabWired, joined by two FIFOs. Sets addr to the
# fleet API address. Extra arguments go to labwired-node.
start_sim_chain() {
    local device="$1" deadline
    shift
    cargo xtask device-build "$device" --out "$logs/device"
    mkfifo "$logs/uplink.fifo" "$logs/downlink.fifo"
    start gateway bench/gateway.json5 "$bin_dir/edge-gateway" --spool "$logs/spool.db" \
        --field-link "$logs/uplink.fifo" --field-link-out "$logs/downlink.fifo"
    start server bench/client.json5 "$bin_dir/fleet-server" --db "$logs/fleet.db" \
        --device "$device" 127.0.0.1:0
    addr=""
    deadline=$((SECONDS + 15))
    while [[ -z "$addr" ]]; do
        check_processes
        if ((SECONDS >= deadline)); then
            echo "Fleet server did not report a listening address" >&2
            exit 1
        fi
        sleep 0.1
        addr="$(fleet_addr)"
    done
    start node bench/client.json5 "$bin_dir/labwired-node" --build "$logs/device" \
        --field-link-out "$logs/uplink.fifo" --field-link-in "$logs/downlink.fifo" "$@"
}

# Prints the browser that renders the dashboard: $CHROME, or an installed one.
find_chrome() {
    local name
    for name in "${CHROME:-}" google-chrome google-chrome-stable chromium chromium-browser; do
        if [[ -n "$name" ]] && command -v -- "$name"; then
            return 0
        fi
    done
    echo "No Chrome or Chromium found; install one or set CHROME to its path" >&2
    return 1
}

# Prints the DOM of a page after its scripts ran for a few virtual seconds.
render() {
    local chrome
    chrome="$(find_chrome)"
    # The sandbox needs privileges that containers lack; only our own page loads.
    timeout 60 "$chrome" --headless --no-sandbox --disable-gpu --no-proxy-server \
        --user-data-dir="$logs/chrome" --virtual-time-budget=5000 --dump-dom "$1" \
        2>"$logs/chrome.log"
}

# Prints the fault IDs in stdin, one per line, sorted, repeats included.
fault_ids() {
    { grep -oE '(dropped|delayed|out_of_range|silent)-[0-9a-f]{32}-[0-9]+-[0-9]+' || true; } | sort
}
