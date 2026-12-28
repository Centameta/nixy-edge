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
