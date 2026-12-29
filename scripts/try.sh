#!/usr/bin/env bash
# A one-minute tour of nixy-edge: swap a sensor on the simulated node, change a
# resistor in LabWired's RC reference circuit, then run the S1 slice (firmware in LabWired -> gateway -> fleet server -> dashboard)
# from a clean rebuild of the chain, with injected faults and its eight checks.
# Everything here is simulation.
#
# It is the default command of the image that the repository's Dockerfile
# builds, and also runs from a checkout with the development environment
# (docs/development.md). Set NIXY_TRY_OUT to a directory to keep the results.
set -euo pipefail

cd "$(dirname "$0")/.."
export NIXY_AGENT="${NIXY_AGENT:-try-script}"
export NIXY_TASK="${NIXY_TASK:-quickstart}"

section() { printf '\n== %s\n\n' "$1"; }

section "1/3  Swap the node's BME280 for a BMP280 and compare the readings"
echo "The same STM32 firmware runs in LabWired with each sensor at five temperatures."
cargo xtask swap-sensor --sensor bmp280

section "2/3  Change R1 in the RC reference circuit from 10k to 10.5k"
echo "The same firmware measures how fast the capacitor charges in both circuits."
cargo xtask swap-part --part R1 --value 10.5k

section "3/3  Run the S1 slice: rebuild, start the chain, inject faults, check"
cargo xtask slice --clean

if [[ -n "${NIXY_TRY_OUT:-}" ]]; then
    mkdir -p "$NIXY_TRY_OUT"
    cp -r target/slice-runs target/swap-runs "$NIXY_TRY_OUT/"
    echo
    echo "Copied the run directories to $NIXY_TRY_OUT"
fi

cat <<'TXT'

Next, in a shell in the same environment:
  cargo xtask swap-part --part C1 --value 220n              change another part
  cargo xtask debug --break main.rs:224 --print sequence    stop the firmware at a source line
  docs/sim-slice.md                                         what each check shows, and what it does not
TXT
