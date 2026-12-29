#!/usr/bin/env bash
# Runs the three mobile gateway checks with the gateway built for 64-bit ARM,
# the processor type of the phone, under QEMU's CPU emulation. The other
# programs run natively. This covers the processor only: there is no Android in
# it, and so no app limits, Doze, radio, or battery.
#
# Needs qemu-user and gcc-aarch64-linux-gnu (Debian and Ubuntu names).
set -euo pipefail

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."

target=aarch64-unknown-linux-gnu
compiler=aarch64-linux-gnu-gcc
emulator=qemu-aarch64
sysroot=/usr/aarch64-linux-gnu

for dist in apps/dashboard/dist apps/mobile-ui/dist; do
    if [[ ! -f "$dist/index.html" ]]; then
        echo "Build $dist first: (cd ${dist%/dist} && trunk build --locked)" >&2
        exit 1
    fi
done
for tool in "$compiler" "$emulator"; do
    if ! command -v "$tool" >/dev/null; then
        echo "Missing $tool: apt-get install qemu-user gcc-aarch64-linux-gnu" >&2
        exit 1
    fi
done

rustup target add "$target"
CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER="$compiler" \
    cargo build --locked -p mobile-gateway --target "$target"
binary="$PWD/target/$target/debug/mobile-gateway"

work="$(mktemp -d)"
trap 'rm -rf -- "$work"' EXIT
# exec keeps the process ID, so the checks' kill -9 reaches the gateway.
cat >"$work/mobile-gateway" <<EOF
#!/bin/sh
echo started >>"$work/starts"
exec $emulator -L $sysroot "$binary" "\$@"
EOF
chmod +x "$work/mobile-gateway"

for check in gateway dedupe config; do
    : >"$work/starts"
    MOBILE_GATEWAY_BIN="$work/mobile-gateway" bash "bench/check-mobile-$check.sh"
    if [[ ! -s "$work/starts" ]]; then
        echo "check-mobile-$check.sh did not use the ARM build" >&2
        exit 1
    fi
done

echo "Mobile ARM bench passed: gateway, dedupe and config checks with the $target build"
