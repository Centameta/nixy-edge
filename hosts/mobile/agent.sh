#!/data/data/com.termux/files/usr/bin/bash
# Runs inside Termux and does what phone-check.py asks. Termux has to start the
# gateway, because Android limits an app's processes, not those of `adb shell`.
#
# adb and Termux are different users, so they share two folders: adb writes the
# commands ("<id> <verb>") to $inbox, and this script writes logs and answers
# to $outbox.
set -u

inbox=/data/local/tmp/nixy
outbox=/sdcard/nixy
home="$HOME/nixy"
gateway=

start_gateway() {
    cd "$home" || return 1
    ZENOH_CONFIG="$inbox/client.json5" ./mobile-gateway --store "$home/phone.db" \
        --ui-dir "$home/ui" --batch-max 16 127.0.0.1:8083 >>"$outbox/gateway.log" 2>&1 &
    gateway=$!
}

install_package() {
    rm -rf "$home" && cp -R "$inbox/package" "$home" && cd "$home" &&
        sha256sum -c SHA256SUMS && chmod +x mobile-gateway
}

run() {
    case "$1" in
    install) install_package ;;
    start) start_gateway ;;
    kill) kill -9 "$gateway" && { wait "$gateway" || true; } ;;
    alive) kill -0 "$gateway" ;;
    usage) grep -E '^(VmRSS|Threads):' "/proc/$gateway/status" && uname -rm ;;
    wake-lock) termux-wake-lock ;;
    wake-unlock) termux-wake-unlock ;;
    *) echo "unknown command $1" && return 2 ;;
    esac
}

last=
echo ready >"$outbox/agent"
while true; do
    if read -r id verb <"$inbox/command" && [[ "$id" != "$last" ]]; then
        last="$id"
        if [[ "$verb" == quit ]]; then
            [[ -z "$gateway" ]] || kill -9 "$gateway"
            rm -f "$outbox/agent"
            exit
        fi
        # Not in a subshell, so that run can set the gateway's process ID.
        run "$verb" >"$outbox/output" 2>&1
        echo "$id $?" >"$outbox/answer.new"
        mv "$outbox/answer.new" "$outbox/answer"
    fi 2>/dev/null
    sleep 0.5
done
