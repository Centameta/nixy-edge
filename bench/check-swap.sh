#!/usr/bin/env bash
# Swaps the reference device's sensor and compares what the same firmware
# reports: a BMP280 must read the same, and a BME280 at an address the firmware
# does not use must be reported as unreadable.
set -euo pipefail

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."

fail() {
    printf '%s\n' "$*" >&2
    exit 1
}

output="$(cargo xtask swap-sensor --sensor bmp280)" || fail "The BMP280 swap failed: $output"
[[ "$output" == *"Same: "* ]] || fail "The BMP280 swap gave no verdict: $output"

if output="$(cargo xtask swap-sensor --sensor bme280 --i2c-address 0x76)"; then
    fail "A sensor at the wrong address passed: $output"
fi
[[ "$output" == *"Unreadable: "* ]] || fail "The wrong address was not reported as unreadable: $output"

echo "Swap bench passed: BMP280 reads the same, wrong address reported as unreadable"
