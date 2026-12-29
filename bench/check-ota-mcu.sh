#!/usr/bin/env bash
# Verifies the MCU OTA package fixtures and builds the Embassy Boot
# bootloader and the stm32-node firmware for thumbv7m-none-eabi.
#
# This is a container check only: the ELFs are linked, not flashed. Real
# swap/revert and power-loss behavior on a NUCLEO-F103RB is hardware-gated
# (M4-H2/M4-H3, see firmware/stm32-bootloader/README.md).
set -euo pipefail
export LC_ALL=C

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."

# MCU package fixture signature/tamper tests.
cargo test --locked -p ota

# Host layout tests for the §4.7.2 partition table.
cargo test --locked -p stm32-bootloader

# The bootloader and the node firmware both link for the STM32F103RB.
cargo build --locked -p stm32-bootloader --features firmware --target thumbv7m-none-eabi --release
cargo build --locked -p stm32-node --features firmware --target thumbv7m-none-eabi --release

bin_dir="${CARGO_TARGET_DIR:-target}/thumbv7m-none-eabi/release"
for elf in stm32-bootloader stm32-node; do
    path="$bin_dir/$elf"
    if [[ ! -s "$path" ]]; then
        echo "Missing firmware ELF: $path" >&2
        exit 1
    fi
    if [[ "$(head -c 4 "$path" | od -An -tx1 | tr -d ' \n')" != "7f454c46" ]]; then
        echo "Not an ELF file: $path" >&2
        exit 1
    fi
done

echo "OTA MCU check passed: MCU package fixtures verified, embassy-boot bootloader and stm32-node build for thumbv7m-none-eabi"
